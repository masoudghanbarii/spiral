//! spiral-core - the pure domain layer of the ADR-0001 D2 workspace.
//!
//! Takes data and returns data: no I/O, no clock, no process spawning; time
//! is passed in as a parameter. Enforced by `tests/purity.rs`.

pub mod action_catalog;
pub mod action_class;
pub mod activity_search;
pub mod admission;
pub mod agent_archive;
pub mod agent_conversation;
pub mod agent_usage;
pub mod agent_words;
pub mod alerting;
pub mod api_error;
pub mod app;
pub mod archive;
pub mod artifact_registry;
pub mod assignment;
pub mod attention;
pub mod attribution;
pub mod authz;
pub mod automation;
pub mod automation_yaml;
pub mod backend;
pub mod background_failure;
pub mod batch;
pub mod branch_status;
pub mod capabilities;
pub mod chat;
pub mod checkpoint;
pub mod ci;
pub mod ci_feedback;
pub mod ci_poll;
pub mod cleanup;
pub mod cli_version;
pub mod cmd_safety;
pub mod commit_attribution;
pub mod compaction;
pub mod confidence;
pub mod confidence_gate;
pub mod connectors;
pub mod context;
pub mod context_usage;
pub mod contract;
pub mod cost;
pub mod credential_resolution;
pub mod credential_scopes;
pub mod credential_session;
pub mod credits;
pub mod dashboard;
pub mod decide;
pub mod defects;
pub mod definition;
pub mod delivery;
pub mod delivery_gaps;
pub mod delivery_limits;
pub mod desk;
pub mod desktop;
pub mod diff_guard;
pub mod display;
pub mod dora;
pub mod eligibility;
pub mod error_classification;
pub mod evidence;
pub mod experiment;
pub mod factory;
pub mod factory_automation;
pub mod factory_diff;
pub mod factory_lifecycle;
pub mod factory_line;
pub mod failed_step;
pub mod failure_cause;
pub mod failure_reason;
pub mod feature_map;
pub mod fetch_enrichment;
pub mod fetch_policy;
pub mod filled_values;
pub mod flags;
pub mod force_start;
pub mod forecast;
pub mod git_identity;
pub mod governance;
pub mod graph;
pub mod grouping;
pub mod harness;
pub mod hooks;
pub mod identity;
pub mod image_variant;
pub mod inbox;
pub mod ingest_daemon;
pub mod instructions;
pub mod intake;
pub mod intake_registry;
pub mod intake_source;
pub mod intent;
pub mod keybindings;
pub mod lease;
pub mod lifecycle;
pub mod linkage;
pub mod live_runs;
pub mod loop_guard;
pub mod memory;
pub mod memory_tiers;
pub mod merge_gate;
pub mod merge_method;
pub mod merge_permissions;
pub mod metrics;
pub mod migrate;
/// The pure half of the provider model discovery subsystem (issue
/// #352): provider endpoint config, the discovery cache with
/// event-driven invalidation, the opaque model identifier parser and
/// the live-model ordering of a dispatch plan.
pub mod model_discovery;
pub mod model_fallback;
pub mod model_pin;
pub mod model_resolver;
/// Grace-period gating for desktop completion notifications (issue
/// #1967): the pure scheduler that gates toast scheduling off the folded
/// transitions into completion-family states, cancels pending toasts on
/// continuation runs within the grace window, and pauses/restores around
/// stale snapshots.
pub mod needs_you;
pub mod notification_content;
pub mod notification_grace;
pub mod notifications;
pub mod notify;
pub mod observability;
pub mod operations;
pub mod outbox;
pub mod owners;
pub mod payload;
pub mod permissions;
pub mod pipeline;
pub mod platform;
/// Plugin and extension loading validation for factory targets (issue
/// #293): the reference type, the classed errors and the two-layer
/// validation the issue asks for (definition load and run queue).
pub mod plugins;
pub mod plural;
pub mod pr_import;
pub mod profiles;
pub mod projects;
pub mod provenance;
pub mod quality;
pub mod quota;
pub mod quota_hold;
pub mod reconcile;
pub mod recover;
pub mod redact;
pub mod redact_patterns;
pub mod redaction;
pub mod refresh;
pub mod relay;
pub mod release;
pub mod rename;
pub mod repair_intake;
pub mod repo_slug;
pub mod result_delivery;
pub mod retry;
pub mod review;
pub mod review_feedback;
pub mod review_history;
pub mod run_activity;
pub mod run_artifact;
pub mod run_control;
pub mod run_diff;
pub mod run_events;
pub mod run_lifecycle;
pub mod run_liveness;
pub mod run_log;
pub mod run_ownership;
pub mod run_summary;
pub mod run_type;
pub mod run_view_merge;
pub mod runbook;
pub mod runner;
pub mod runner_image;
pub mod runner_log;
pub mod runner_resolve;
pub mod running;
pub mod scanner;
pub mod schedule_edit;
pub mod scheduler;
pub mod schema;
pub mod scorecard;
pub mod secrets;
pub mod settings_fetch;
pub mod settings_sync;
pub mod settings_tabs;
pub mod shortcuts;
pub mod sidebar_scope;
pub mod signatures;
pub mod skill_usage;
pub mod skills;
pub mod span;
pub mod stage_action;
pub mod stage_history;
pub mod stage_pipeline;
pub mod state;
pub mod state_ordering;
pub mod stdout_sanitizer;
pub mod stream_alerts;
pub mod stream_client;
pub mod stuck;
pub mod subagent;
pub mod subscription_runner;
pub mod supersession;
pub mod switches;
pub mod sync;
pub mod sync_plan;
pub mod task_chat;
pub mod terminal_blocks;
pub mod throughput;
pub mod time_travel;
pub mod tool_errors;
pub mod trace_redaction;
pub mod tracker;
pub mod transcript;
pub mod trigger_engine;
pub mod turn_activity;
pub mod ui_state;
pub mod untrusted;
pub mod usage;
pub mod user_state;
pub mod verdict_aggregation;
pub mod verify;
pub mod version_registry;
pub mod watch;
pub mod work_session;
pub mod work_type;
pub mod workspace;
pub mod workspace_scope;
pub mod worktree_guard;
/// The pure logic of the auto-refreshing diff tabs (issue #1567): a
/// per-run worktree write watcher's debounce window, the freshness stamp
/// a diff tab shows, the content-hash change detector, and the scroll
/// anchor that survives a refresh. Filesystem reads, the `git` spawns and
/// the clock live in the serve layer (ADR-0001 D2).
pub mod worktree_watch;

// Issue #470 per-profile secret scoping (own group avoids sibling mod conflicts).
pub mod secret_scope;

/// The JSON vocabulary `span.attrs` is spelt in, re-exported so tests and
/// tools that build spans can name it as `spiral_core::serde_json` without
/// their own dependency on it.
pub use serde_json;
