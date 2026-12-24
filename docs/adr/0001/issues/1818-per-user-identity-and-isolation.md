# Issue #1818: Per-user identity with filesystem isolation for agent workspaces

- **Status:** Design note (in-repo RFC)
- **Issue:** #1818
- **Date:** 2026-12-21

## Summary

Spiral currently has a single-user operational model. The agent daemon runs
one agent at a time under one host context, and Spiral's trace store,
scorecards, and factory definitions attribute work to items and stages, never
to a person. This design note proposes building multi-user support as a
complete capability: an identity layer plus per-user filesystem isolation for
agent runs.

## Non-goal: Attribution-only identity

**Shipping username tagging on spans without execution isolation would falsely
imply credentials are separated.** Identity and isolation must land together,
or identity must be visibly gated behind isolation. This is the first pitfall
and is explicitly rejected.

Any future proposal that lacks execution isolation will be routed to this
design note for discussion instead of shipping as a misleading auth-only
feature.

## Proposed design

### 1. Principal concept in spans

Each span records the acting user via an optional `principal` field. This is
a stable, immutable identity — never a mutable display name. Spans predating
the field read as `None` (unattributed).

### 2. Scorecard attribution

Scorecards capture the `principal` from the run's `run_started` span, enabling
grouping and filtering of outcomes per principal.

### 3. Per-user credential scoping

Each run resolves provider, Git, and SSH credentials from a per-user profile
rather than a single shared host context. Falls back to the factory's
configured profile for single-user deployments.

### 4. Per-user workspace roots

Per-user directories under dedicated roots with OS-level permission
boundaries. Ownership set at creation, runs confined to the owning user's
root. Layered on top of the existing per-run worktree isolation
(`workspace_scope`).

### 5. Per-user budget and frozen-path scoping

The factory definition accepts per-user budgets and frozen paths, enforced by
the runner. A per-user budget cap halts a run when exhausted; the run parks
rather than borrowing another user's allowance.

### 6. Authenticated API endpoints

`spiral serve` and the JSON API require an identity for mutating endpoints,
with sessions bound to the authenticated principal.

## Implementation boundaries

- **Pure core** (`spiral-core`): principal field on spans, scorecard
  attribution, workspace scope principal binding, `check_principal` isolation
  boundary.
- **Daemon boundary** (`spiral-exec`/`spiral-cli`): per-user credential
  resolution, workspace root confinement, budget enforcement.
- **API boundary**: authenticated sessions for mutating endpoints.

## Pitfalls avoided

1. **Attribution-only identity** — identity and isolation land together.
2. **Single shared host context** — scoped as a capability, not a login page.
3. **Scope creep via RFCs** — out-of-scope proposals route to this design note
   with an explicit accept/defer decision.