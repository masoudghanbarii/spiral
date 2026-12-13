---
title: The Phase 5 cutover
description: From the Python daemon to the Rust intake + runner — the exact switch.
---

When D1 (intake) and D2 (runner) are proven in `shadow`:

1. Stop the Python daemon: `launchctl bootout gui/$(id -u)/com.issuesagent.daemon`
2. Point the GitHub webhook at the Rust intake listener
3. Set `[modes].intake = "on"` in `factory/factory.toml`
4. Watch the first `event_seen` span in the trace store
5. Remove the launchd job only after a week of green runs

Rollback: re-enable the Python daemon, flip `intake` back to `off`. The relay and the webhook stay the same.
