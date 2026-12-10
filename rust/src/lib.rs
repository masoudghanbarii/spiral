//! spiral-dashboard — Rust port of the issue-agent lifecycle dashboard.
//!
//! Rewritten from Python for issue #7.
//! `core` is the pure lifecycle logic (agent_dashboard_core.py);
//! `server` is the thin loopback HTTP server (agent_dashboard.py);
//! `page` is the single-file dashboard HTML, byte-identical to the Python.

pub mod core;
pub mod page;
pub mod server;
