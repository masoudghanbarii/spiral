---
issue: 157
pr: 279
area: runs
status: shipped
date: 2026-12-14
---
# Scoped agent permissions for elevated CI workflow editing

A work item that asks for elevated capability (its `workflow-edit`,
`dependency-update` or `secret-read` label, or a queued payload declaring a
matching changed path) resolves, at job-scheduling time and before any
worktree provisioning, against the operator's `[permissions]` manifest in
`factory/factory.toml`: a capability declined (`opt_in = false`) — or never
declared — fails the run fast with a structured diagnostic (capability,
missing scope, enabling `permissions.<id>.opt_in` path), a
`permission_denied` span and a distinct permission-denied failure class in
the fold, scorecards and dashboard, attempting nothing. A granted run is
provisioned with exactly the union of the authorized scopes — no
auto-expansion — recorded as a `permission_granted` span with its
capabilities and scopes. The parse rejects an implicit (defaulted-true)
opt-in and any capability id outside the closed vocabulary; the manifest's
absence leaves every run exactly as before.
