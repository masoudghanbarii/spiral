---
issue: 139
pr: 223
area: intake
status: shipped
date: 2026-12-13
---
# Webhook loop guard: the daemon never re-triggers itself

The daemon now recognizes its own webhook activity — and that of known
bots — by stable numeric account id, so renaming or display-name clashes
cannot smuggle a self-trigger back in, and a per-issue/PR run-count
ceiling bounds any runaway conversation within a time window. Every
blocked event is recorded on a `loop_guard_rejection` span that names
the reason, and events that cannot be correlated become an
`unmatched_webhook` span instead of a silent drop, so loops are visible
the moment they start. Guard behavior is tunable under `[loop_guard]` in
`factory/factory.toml`.
