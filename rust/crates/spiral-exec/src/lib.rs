//! spiral-exec — everything that spawns a process (ADR-0001 D2): `gh` reads
//! and writes, agent runs, health probes. External effects sit behind traits
//! here (`GitHub`, `AgentRunner`, `Prober`); tests use in-memory fakes, so no
//! test touches the network. Depends on `spiral-store`; depends on nothing
//! that reaches the outside world below this crate.
//!
//! Shell for now (ADR-0001 phase 2); the crate boundary and dependency
//! direction already stand.

#[cfg(test)]
mod tests {
    /// Placeholder smoke test until the exec adapters land (ADR-0001 phase 2).
    #[test]
    fn crate_smoke() {
        assert_eq!(2 + 2, 4);
    }
}
