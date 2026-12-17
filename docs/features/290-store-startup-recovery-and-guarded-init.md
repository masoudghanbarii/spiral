---
issue: 290
pr: 1146
area: core
status: shipped
date: 2026-12-17
---
# Store startup recovery: the guarded initialization with backup and salvage

Both startup edges — the desktop app's `Shell::new` and the daemon's
`AgentDashboard::new` — open the store home through one guard
(`spiral-store/src/startup_recovery.rs`), so a stale schema an older
build wrote is classified, backed up and rebuilt exactly once instead
of crashing the launch. The classifier reads only the schema-mismatch
vocabulary and refuses every environment kind first — permission, disk
full, read-only, I/O — so recovery can never reset a refused home. The
stale home is backed up completely before any destructive step, then
salvaged per file through its own parse gate: `settings.json`,
`setups/records/**` and the trace JSONL, whose lines survive only as
valid schema spans with ids and order intact; cursors, locks and
indexes are machine state, never copied. One attempt, structurally;
unclassified errors and first launches propagate unchanged.
