//! spiral-cli — the edge of the workspace (ADR-0001 D2): the `spiral`
//! binary, CLI parsing, the loopback dashboard and all of its file I/O.
//!
//! `serve` is the loopback HTTP server (all I/O lives here; the pure logic
//! lives in `spiral-core::lifecycle`); `page` is the single-file dashboard
//! HTML, byte-identical to the Python.

pub mod factory;
pub mod ingest;
pub mod page;
pub mod serve;
