---
issue: 1720
pr: 7375
area: runs
status: shipped
date: 2027-01-02
---
# Per-run attachment isolation for agent runs

Agent runs read attachments from their own run-scoped directory and explicit per-message references, never from a shared newest-first lookup or another run's files. Operators control enforcement per factory or target with `attachment_policy` (`off`, `shadow`, `on` and `allow_shared`), with shadow mode logging what would have been blocked. Attachment manifests, cross-run access attempts and isolation violation counts appear on timelines, live runs, the factory view, scorecards and the JSON API.
