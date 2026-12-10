//! spiral-store — the trace store and file-based ingest adapters (ADR-0001
//! D2): appends spans, holds cursors, reads and writes files only. It sits
//! between the pure core (which it depends on) and `spiral-exec` (which
//! depends on it). Process spawning lives in `spiral-exec`, never here.
//!
//! Shell for now (ADR-0001 phase 2, issue F2 lands the JSONL store); the
//! crate boundary and dependency direction already stand.

#[cfg(test)]
mod tests {
    /// Placeholder smoke test until the trace store lands (ADR-0001 phase 2).
    #[test]
    fn crate_smoke() {
        assert_eq!(2 + 2, 4);
    }
}
