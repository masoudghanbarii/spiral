//! spiral-core — the pure domain layer of the ADR-0001 D2 workspace.
//!
//! Takes data and returns data: no I/O, no clock, no process spawning; time
//! is passed in as a parameter. Enforced by `tests/purity.rs`.

pub mod app;
pub mod decide;
pub mod factory;
pub mod ingest_daemon;
pub mod lifecycle;
pub mod scorecard;
pub mod span;
pub mod state;
pub mod verify;
