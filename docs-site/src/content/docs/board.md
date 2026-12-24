---
title: The project board and the label taxonomy
description: How Spiral work is tracked on GitHub Projects — board lanes, the dispatch gate, and the category labels that carry priority.
---

The project board is the queue. [Spiral Project] lives on GitHub next to the
code it tracks, and every surface that reads Spiral's work reads GitHub now.

## The board lanes

The board's Status field is the board's own vocabulary, managed by hand:

| Lane | Meaning | What the fleet does |
| --- | --- | --- |
| **Backlog** | Not started | Nothing — parked work |
| **Todo** | Queued | The bridge arms the issue (`agent-ready` label); the fleet works it in order |
| **In progress** | Actively being worked on | Armed first — the current run (the agent runs **one by one**) |
| **In review** | Under review | Nothing — a PR is open on the item |
| **Done** | Completed per the delivery gates | The bridge moves finished rows here automatically |

## How the work moves

1. **The board is the only door.** The daemon enforces a dispatch gate: a run
   may only start for an issue armed with the `agent-ready` label, and the
   only thing that arms issues is the board
   (`issue-agent/board_bridge.py`, launchd `com.issuesagent.board-bridge`,
   sweep every ~30 s). Every arm is one real GitHub label event, so the
   arm rides the same webhook relay every other event rides.
2. **One agent at a time.** The runner serializes runs; In-progress items
   are armed first, then Todo items, in board order. Priority is the
   board's own sort.
3. **DoD moves the row.** When a run's work ships per the delivery gates
   (green CI → merged → the issue closed by the daemon), the next sweep
   moves the board row's Status to **Done** — idempotently, and only on
   the finished issue's own row. Closed issues arm nothing and are never
   re-opened from the queue side; issues that are done/resolved receive no
   further sync writes at all.

## The label taxonomy

The boards' categories used to be Jira epics. They are **labels** now —
one label per category, stamped on every open issue at filing time:

| Label | Category |
| --- | --- |
| `APP` | Desktop, web dashboard, mobile, companion, egui |
| `DESIGN` | Design tokens, logo, icons, theme, components, motion, onboarding, a11y |
| `RUNNER` | Agent execution, spawn, engine, subprocess, retry, resume, teardown |
| `STORE` | Trace store, span, state fold, JSONL, SQLite, persistence, migration |
| `SECURITY` | Credentials, tokens, OAuth, secrets, redaction, sandbox, isolation, permissions |
| `MODELS` | Model catalog, providers, fallback chain, context, compaction, cost, quota |
| `QUEUE` | Queueing, scheduling, cron, dispatch, concurrency, wake, admission |
| `WORKSPACES` | Worktrees, git operations, branch, checkout, repo identity |
| `INTEGRATIONS` | GitHub, forges, CI checks, webhooks, MCP, trackers |
| `OPS` | Release, packaging, installer, self-update, observability, diagnostics, health, daemon |
| `VERIFY` | Verifier, scorecard, DQS, merge gate, rubric, quality |
| `FLEET` | Multi-host, SSH, pairing, relay, placement |
| `ORCHESTRATION` | Subagents, delegation, agent-to-agent, memory, skill, intake, triage |
| `CLI & DOCS` | spiral-cli, YAML, factory config, docs, ADR, design system |
| `INVESTIGATION` | Investigation, root cause, forensics, audit, spike, research |

The same category word rides every filed issue's body trailer
(`spiral-watcher:taxonomy`), and both are decided by one classifier
(`watch.classify_category`) — filing stamps the label, so priority
identification reads labels straight off the board.

## What left

Jira (project SPR, board 2) was the prioritization lens until 2026-12-22;
its epics, lanes and write-back are retired — see the stub [Jira (retired)].
No Jira↔GitHub sync runs anymore; the board's own bridge and the daemon's
label gate replaced it.

[Spiral Project]: https://github.com/users/masoudghanbarii/projects/1/views/1
[Jira (retired)]: /spiral/jira/
