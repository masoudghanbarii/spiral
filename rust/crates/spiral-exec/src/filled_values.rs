//! Re-export of the filled-values registry and scrubber for runner callers
//! (`spiral_exec::filled_values`, issue #1641). The types live in
//! `spiral_core::filled_values` so `spiral-store` (span JSONL append) and
//! `spiral-cli` (`spiral serve`) share the exact same boundary layer without
//! dependency cycles.

pub use spiral_core::filled_values::*;
