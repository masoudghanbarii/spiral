---
issue: 298
pr: 1426
area: ui
status: shipped
date: 2026-12-18
---
# Opt-in desktop notifications for attention events

Spiral now tells the operator when an agent needs attention — a run failed, an item parked (with the park's own words), or the merge gate held a head — through a channel that starts silent and stays honest. A watcher thread beside `spiral serve` re-folds the trace store every 15 seconds and derives the attention kinds from the fold's own transition trace (issue #209) rather than span-kind lists; every detected event is appended to `notifications/events.jsonl` under the spiral home, the durable fallback record that `GET /api/notifications` (new, `read:notifications` scope, `?limit=` capped) serves newest-first, and a native popup is attempted only when the operator opted in. The opt-in lives in the app's top bar (`Notifications`, default off) and rides issue #297's write-through as synced user-state vocabulary, so the watcher re-reads it each tick from the console credential's `app` namespace and fails closed on any unreadable store.

The native send is a process spawn, no new dependency (ADR-0001 D13): `osascript display notification` on macOS, `notify-send` on Linux, every other platform and every failure falling back to the log the event is already in; the AppleScript string grammar escapes attacker-shaped item names and failure notes. The watcher is restart-quiet — its first pass seeds the dedup registry from what the store already holds, so a restart replays nothing — and the registry is bounded (a quarter pruned past 50,000 keys), so one span answers exactly once across years of ticking.
