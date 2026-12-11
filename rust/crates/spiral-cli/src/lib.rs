//! spiral-cli — the edge of the workspace (ADR-0001 D2): the `spiral`
//! binary, CLI parsing, the loopback dashboard and all of its file I/O.
//!
//! `serve` is the loopback HTTP server (all I/O lives here; the pure logic
//! lives in `spiral-core::lifecycle`); `page` is the single-file dashboard
//! HTML, byte-identical to the Python. `score` is the scorecard command
//! (ADR-0001 F7). `update` is the pull-based self-delivery command
//! (ADR-0001 D16).

pub mod factory;
pub mod ingest;
pub mod metrics;
pub mod page;
pub mod release_check;
pub mod run;
pub mod score;
pub mod serve;
pub mod update;
