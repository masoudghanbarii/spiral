//! spiral-exec — everything that spawns a process (ADR-0001 D2): `gh`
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
pub mod audit;
pub mod credproxy;
pub mod deliveries;
pub mod dispatcher;
pub mod executor;
pub mod github;
pub mod ingest_github;
pub mod prober;
pub mod rotation;
pub mod runner;
pub mod sandbox;
pub mod sandbox_http;
pub mod sandbox_manager;
pub mod sandbox_provider;
pub mod stream;
pub mod workspace;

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
