---
issue: 143
pr: 262
area: verify
status: shipped
date: 2026-12-13
---
# Test isolation helpers: GlobalGuard and fresh-store truncation

The suite gains `spiral-cli::test_support`: a `GlobalGuard` that restores
every process-global on drop (including through panics), a `FreshStore`
that per-test replaces the JSONL journal home (the truncate-in-order
equivalent, removed on drop), and a leaked-connection assertion — the
order-dependence and global leaks the issue anticipated can no longer
accumulate by construction. The serve.rs websocket-response literal
absorbed by an earlier botched merge is repaired too.
