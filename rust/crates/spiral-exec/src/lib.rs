//! spiral-exec — everything that spawns a process (ADR-0001 D2): `gh`
//! reads and writes (the writes start in V2 with the commit status,
//! issue #26), agent runs and health probes later. External effects
//! sit behind traits here (`GitHub` today; `AgentRunner`, `Prober` with the
//! phases that need them); tests use in-memory fakes, so no test touches the
//! network. The one spawn `GhCli` makes is the `gh` CLI itself (ADR-0001
//! D12), killed 30 seconds in per call (issue #16). Depends on
//! `spiral-store`; depends on nothing that reaches the outside world below
//! this crate.

pub mod executor;
pub mod github;
pub mod ingest_github;
