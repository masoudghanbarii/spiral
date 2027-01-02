//! spiral-cli - the edge of the workspace (ADR-0001 D2): the `spiral`
//! binary, CLI parsing, the loopback dashboard and all of its file I/O.
//!
//! `serve` is the loopback HTTP server (all I/O lives here; the pure logic
//! lives in `spiral-core::lifecycle`); `page` is the single-file dashboard
//! HTML, byte-identical to the Python. `score` is the scorecard command
//! (ADR-0001 F7). `analyze` is the engine analysis command (issue #37).
//! `update` is the pull-based self-delivery command (ADR-0001 D16).
//! `assignment` is the rotation's operator edge (issue #107).

pub mod agent_usage;
pub mod agents;
pub mod analyze;
pub mod assignment;
pub mod automation;
pub mod batch;
pub mod canon;
pub mod ci;
pub mod classify;
pub mod client_bundle;
pub mod config_diff;
pub mod connect;
pub mod connection_lifecycle;
pub mod credproxy;
pub mod desktop;
pub mod dora;
pub mod error_slots;
pub mod experiment;
pub mod factory;
pub mod factory_line;
pub mod factory_secrets;
pub mod factory_spec;
pub mod failure_log;
pub mod gate;
pub mod governance;
pub mod help;
pub mod holds;
pub mod hooks;
pub mod ingest;
pub mod intake;
pub mod lan_endpoint;
pub mod line_runs;
pub mod maintain;
pub mod mcp_server;
pub mod metrics;
pub mod migrate;
pub mod model_discovery_state;
pub mod models;
pub mod needs_you;
pub mod notify;
pub mod observe;
pub mod outbox;
pub mod owner;
pub mod page;
pub mod pr;
pub mod quality;
pub mod release_check;
pub mod report;
pub mod retry;
pub mod run;
pub mod scanner;
pub mod score;
pub mod serve;
pub mod signin;
pub mod skill_usage;
pub mod stage;
pub mod stage_index;
pub mod sync;
pub mod template;
pub mod test_support;
pub mod triggers;
pub mod update;
pub mod verify;
pub mod watchouts;
