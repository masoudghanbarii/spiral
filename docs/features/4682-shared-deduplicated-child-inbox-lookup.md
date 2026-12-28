---
issue: 4682
pr: 4955
area: runs
status: shipped
date: 2026-12-28
---
# Shared, deduplicated child-inbox lookup so permits are never held during scans

A parent run can now own subagents: each carries an identity, an inbox and a
lifecycle state the trace store folds alongside the work-item states. Actions
needing approval serialize through one permission permit held only for its
action, and inbox resolution is a shared lookup owned by the parent: it
resolves once per change, finishes outside the permit, serves every
simultaneous finisher the same view, and claims each entry exactly once. The
update handler routes frames without scanning or waiting, so approval replies
never queue behind a gated action, and terminal inboxes compact so the active
lookup stays bounded for long-lived parents. Off by default; the factory's
`[modes]` table gates the ladder as `subagent`.
