---
title: Jira ticket taxonomy
description: How Spiral work is tracked in Jira — project SPR, category epics, and the Story/Bug split.
---

Spiral's backlog lives in Jira project **Spiral** (`SPR`), board **KAN board** (board 2), with GitHub issues in
[`masoudghanbarii/spiral`](https://github.com/masoudghanbarii/spiral/issues) as the intake source.

Every ticket carries one **category** — in its epic link and as an uppercase prefix in the summary:

```text
[STORE] Span schema and the append-only JSONL trace store
```

## Three ticket types

| Type | Level | Use for | Example |
|---|---|---|---|
| **Epic** | Category | One epic per category — the home for all work in that area | `Store` (`SPR-17`) |
| **Story** | Activity | A feature, capability, or unit of work that delivers something | `[STORE] Span schema and the append-only JSONL trace store` (`SPR-6`) |
| **Bug** | Incident | Broken behaviour, a regression, or an incident to fix | `[RUNNER] agent_timeout does not bound runs orphaned by daemon reloads` (`#99`) |

`Subtask` exists only to split a Story. It is not a category and never carries the prefix.

## Categories

Ten primary categories, four secondary ones. Each is an epic in the backlog.

Examples marked `#N` are GitHub intake issues that will carry that prefix once imported; `SPR-N` examples are
already in Jira.

| Prefix | Epic | Scope | Example |
|---|---|---|---|
| `[APP]` | App | Human-facing clients: desktop (egui/macOS), web dashboard UI, mobile/companion | `[APP] Desktop app shell` (`SPR-13`) |
| `[DESIGN]` | Design | UI/UX and product design: tokens, logo/icons, theme, components, motion, onboarding, visual review, a11y | `[DESIGN] Design tokens and DESIGN.md` (`#45`) |
| `[RUNNER]` | Runner | Agent execution: spawn/launch, engine adapters, subprocesses, retry, resume, teardown | `[RUNNER] Add run resume so interrupted agent work continues after restart` (`#1956`) |
| `[STORE]` | Store | Trace store, state fold, JSONL/SQLite persistence, migrations, indexes, pagination | `[STORE] Add indexed spans store with migration machinery` (`#1862`) |
| `[SECURITY]` | Security | Credentials, tokens, OAuth, secrets, redaction, sandbox/isolation, permissions | `[SECURITY] Per-run egress allowlist and scoped tool permissions` (`#1525`) |
| `[MODELS]` | Models | Model catalog, providers, fallback chains, context/compaction, cost, quota, budgets | `[MODELS] Configurable model fallback chain with failover visibility` (`#1580`) |
| `[QUEUE]` | Queue | Queueing, scheduling, cron, dispatch, concurrency, wake/admission, fairness | `[QUEUE] Add fairness-aware priority scheduling to the job queue` (`#1378`) |
| `[WORKSPACES]` | Workspaces | Worktrees, git operations, branches, checkout, repo identity | `[WORKSPACES] Automatic worktree lifecycle cleanup` (`#404`) |
| `[INTEGRATIONS]` | Integrations | GitHub/forges, CI checks, webhooks, MCP, trackers | `[INTEGRATIONS] GitHub ingest adapter behind a trait` (`SPR-10`) |
| `[OPS]` | Ops | Release, packaging, installer, self-update, observability, diagnostics, health | `[OPS] Release packaging pipeline for pinned runner images` (`#627`) |
| `[VERIFY]` | Verify | Independent verifier, scorecards, DQS, merge gates, rubrics | `[VERIFY] Run scorecard and spiral score` (`SPR-11`) |
| `[FLEET]` | Fleet | Multi-host, SSH, pairing, relay, placement | `[FLEET] Multi-host fleet placement with resource-aware scheduling` (`#1207`) |
| `[ORCHESTRATION]` | Orchestration | Subagents, delegation, agent-to-agent messaging, memory/skills, intake/triage | `[ORCHESTRATION] Named subagent definitions with per-type model` (`#999`) |
| `[CLI & DOCS]` | CLI & Docs | `spiral-cli`, YAML/factory config, docs, ADRs, design system | `[CLI & DOCS] Load and validate factory.toml` (`SPR-9`) |

## Choosing a category

One category per ticket. Pick by **where the code change lands**, not by what the ticket is *about* —
the subject of an issue is usually broader than the seam it touches.

| Ticket | Looks like | Category | Why |
|---|---|---|---|
| Per-run egress allowlist for agent worktrees | Workspaces | `[SECURITY]` | policy lives in the sandbox/credential layer |
| Multi-repo selection for worktree-isolated delegated tasks | Orchestration | `[WORKSPACES]` | the change is in the worktree checkout path |
| Propagate paired-worker identity into the trace store | Fleet | `[STORE]` | it lands in span ingestion |
| Desktop auto-update pipeline | App | `[OPS]` | installer/update subsystem, not UI |

## Story vs Bug

- **Story** — new capability, feature, improvement, or a piece of enabling work.
- **Bug** — something that is broken today: wrong behaviour, regression, incident, data loss.

Both carry the same category prefix; the type is the second axis, not a replacement for it.

The project is team-managed: if `Bug` is missing from the issue-type picker, add it in Project settings →
Issue types first.

## Definition of Done

**Applies to every ticket in `SPR`.** A ticket is not done until all of these are true:

- [ ] **All tests pass** — the full CI checks on the final commit are green (`ci ok`).
- [ ] **Documentation ships with the implementation** — every implementation must include a document change.
  A feature shipped without its ADR and its entry on the
  [features page](https://masoudghanbarii.github.io/spiral/features/) is not completely delivered.
- [ ] **The work is merged to `master`**, the ticket moves to `Done`, and the corresponding GitHub issue is
  marked as closed.

An implementation that passes tests but has no documentation update is still open, not delivered.
Tickets imported from GitHub carry this checklist in their description.

## Labels and priority

Tickets imported from GitHub keep their provenance:

- `github` — every imported ticket
- `gh-<number>` — the source issue number (e.g. `gh-1862`)
- GitHub type labels — `enhancement`, `bug`, `chore`, `documentation`, `security`
- GitHub priority labels, mapped to Jira priority:

| GitHub label | Jira priority |
|---|---|
| `P0-critical` | Highest |
| `P1-high` | High |
| `P2-normal` | Medium |
| `P3-low` | Low |

The original issue URL, state, open date, and label list are kept in each ticket's description footer.

## Workflow

`To Do` → `In Progress` → `Done`.

Backlog placement is the board's backlog; a ticket leaves it when it reaches `Done`. The epic link is how you
slice the backlog by category.

## Filing checklist

1. Pick the category by the seam the change lands in.
2. Prefix the summary: `[CATEGORY] <title>`.
3. Set the type: `Story` for new work, `Bug` for defects.
4. Link the epic for that category.
5. For imported GitHub work, keep `github` + `gh-<number>` labels so the source stays traceable.

## Current inventory

- 14 category epics: `SPR-14` through `SPR-27`, one per category.
- 1,781 Stories imported from GitHub (`SPR-4`–`SPR-13` and `SPR-28` onward). Closed GitHub issues are
  `Done`; open issues are `To Do`.
- 36 bug-labeled issues are queued for import as `Bug` once that issue type is enabled in the project.
- GitHub intake: 1,841 issues; 24 duplicate title groups collapse to 1,817 unique tickets.
