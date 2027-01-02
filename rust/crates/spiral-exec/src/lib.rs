//! spiral-exec - everything that spawns a process (ADR-0001 D2): `gh`
//! reads and writes, the verifier's `opencode` runs, and the health
//! probes of the later phases. External effects sit behind traits here
//! (`GitHub`, `AgentRunner`); tests use in-memory fakes, so no test
//! touches the network. `GhCli` spawns the `gh` CLI and
//! [`agent::OpenCodeRunner`] spawns `opencode`, both killed when their
//! bounded run limit closes in (ADR-0001 D12). Depends on
//! `spiral-store`; depends on nothing that reaches the outside world
//! below this crate.

pub mod agent;
pub mod approval_gate;
pub mod artifact_guard;
pub mod audit;
pub mod backend;
pub mod branch_status;
pub mod checkrun;
/// Signing in to a service, keeping its key, and asking it things (issue #3997).
pub mod connect;
pub mod credential_lifecycle;
pub mod credproxy;
pub mod deferred_install;
pub mod deliveries;
pub mod dispatcher;
pub mod executor;
pub mod filled_values;
pub mod format_check;
pub mod github;
pub mod harness;
pub mod headless;
pub mod ingest_github;
pub mod isolation;
/// The probe half of the model discovery subsystem (issue #352): the
/// real HTTP edge that queries provider model-listing endpoints and
/// parses the answers into listings.
pub mod lease;
pub mod line;
pub mod mcp;
pub mod model_discovery;
pub mod pipeline_runner;
pub mod prober;
pub mod quota_hold;
pub mod recovery;
pub mod relay;
pub mod review_refresh;
pub mod rotation;
pub mod run_control;
pub mod run_recheck;
/// Run resource isolation and lifecycle management (issue #159):
/// process-group isolation, incremental usage reporting via heartbeat
/// spans, and full process-tree cancellation on signal with verified
/// teardown before the execution slot is released.
pub mod run_resource_manager;
pub mod run_secrets;
pub mod runner;
pub mod sandbox;
pub mod sandbox_http;
pub mod sandbox_manager;
pub mod sandbox_provider;
pub mod sandbox_pull;
pub mod scanner;
pub mod stream;
pub mod stream_supervisor;
pub mod sync_reconcile;
pub mod tracker;
/// Windows cmd.exe-safe setup hook script generation (issue #1679).
pub mod windows_setup;
pub mod workspace;
pub mod worktree_guard;
/// Scrub credential patterns out of an on-disk run transcript/log file
/// in place (issue #3370), streaming through the shared scrubber rules.
/// Preserves the file's inode, path and permissions.
pub fn scrub_log(path: &std::path::Path) -> std::io::Result<()> {
    use std::io::Write;
    let raw = std::fs::read(path)?;
    let mut scrubber = spiral_core::scrubber::CredentialScrubber::with_defaults();
    let mut clean = scrubber.push(&raw);
    clean.extend_from_slice(&scrubber.flush());
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    f.write_all(&clean)?;
    f.flush()
}
