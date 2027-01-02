//! spiral-store - the trace store and file-based ingest adapters (ADR-0001
//! D2): appends spans, holds cursors, reads and writes files only. It sits
//! between the pure core (which it depends on) and `spiral-exec` (which
//! depends on it). Process spawning lives in `spiral-exec`, never here.

pub mod alias_store;
pub mod assignment_store;
pub mod attachment_store;
pub mod audit;
pub mod automation_store;
pub mod canon_store;
pub mod catalog_store;
pub mod chat_store;
pub mod checkpoint_store;
pub mod connections;
pub mod corrupted;
/// Crash reports on this machine: one text file per panic, never sent.
pub mod crash;
pub mod credentials;
pub mod credentials_secure;
pub mod credit_ledger;
pub mod custody;
pub mod device_pairing;
pub mod factory_files;
pub mod factory_specs;
pub mod filled_values;
pub mod health;
pub mod hooks;
pub mod ingest;
pub mod intake_admissions;
pub mod intake_claims;
pub mod journal_fault;
pub mod line_proposals;
pub mod line_runs;
pub mod line_templates;
pub mod liveness;
pub mod lock_holder;
pub mod memory_store;
pub mod migrate;
pub mod notifications;
pub mod observability_store;
pub mod outbox;
pub mod owner_directory;
pub mod owner_lock;
pub mod paged_history;
pub mod pipeline_store;
/// The server-side plugin-catalog store (issue #293): the resolution
/// state the validation layer reads, schema-stamped, 0600, written
/// atomically.
pub mod plugin_catalog;
pub mod profile_store;
pub mod provenance;
pub mod regressions;
pub mod retry_store;
/// The versioned run journal (issue #2031): capability declaration,
/// append-style allocation, fence-gated guarded writes, incremental
/// folds, and the snapshot fallback's visible warning.
pub mod run_journal;
pub mod run_logs;
/// The durable ownership epochs of a work item's runs (issue #2030): the
/// claims a pre-execution persist records, the takeovers a forced
/// recovery advances, and the quarantine of fenced payloads.
pub mod run_ownership;
/// The workflow output persistence for finished runs (issue #2033): the
/// top-level output value captured at terminal states, not a step record.
pub mod run_results;
pub mod runtime_record;
/// The session-scoped fold cache (issue #1777): lookups keyed by
/// `(session id, factory version)`, per-session generation counters,
/// narrow invalidation, a settled-session reaper, and per-session
/// hit/miss counters for the JSON metrics surface.
pub mod secrets;
pub mod session_cache;
pub mod settings_file;
pub mod setup_store;
pub mod shortcuts;
pub mod snapshot_rewrite;
pub mod stage_actions;
pub mod stage_history;
pub mod stage_index;
pub mod staged;
pub mod startup_recovery;
pub mod state_root;
pub mod switch_store;
pub mod sync;
pub mod sync_api;
pub mod sync_plan;
pub mod template_store;
pub mod trace;
pub mod trace_batch;
pub mod trace_health;
pub mod trace_index;
pub mod trace_maintenance;
pub mod trigger_state;
pub mod user_state;
pub mod watches;
pub mod workspace_files;
