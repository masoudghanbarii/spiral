---
title: Jira workflow and ticket taxonomy
description: How Spiral work is tracked in Jira — project SPR, the live GitHub + Jira workflow, and the Story/Bug split.
---

> **Live since 2026-12-20.** GitHub stays the public system of record so
> anyone can read, discuss, and reopen work. Jira is the private prioritization lens with a
> **full-context mirror** of every ticket, not a shallow pointer. These two diagrams show the
> ways of working the factory runs today.

## Ways of working — the flow

<figure class="jira-flow">
<svg class="jf-svg" viewBox="0 0 900 590" role="img" aria-labelledby="jf-wow-title jf-wow-desc" xmlns="http://www.w3.org/2000/svg">
  <title id="jf-wow-title">Ways of working: watcher to GitHub issue, Jira prioritization, issue-agent delivery, and status writeback</title>
  <desc id="jf-wow-desc">Five stages in two rows. Row one: spiral-watcher files a public GitHub issue; the GitHub issue and a full-context Jira ticket stay in sync; the product owner prioritizes and marks Ready in Jira, while a fast lane can auto-ready low-risk tickets, setting the agent-ready label and rank on GitHub. Row two: issue-agent consumes agent-ready issues from the Next Up lane one at a time in rank order, and the pull request, CI and merge flow writes status back to Jira and comments on the public issue.</desc>
  <defs>
    <marker id="jf-a-gray" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0 0 L10 5 L0 10 z" class="jf-arrowhead"/></marker>
    <marker id="jf-a-accent" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0 0 L10 5 L0 10 z" class="jf-arrowhead jf-arrowhead-accent"/></marker>
  </defs>

  <g>
    <rect class="jf-card" x="15" y="60" width="265" height="220" rx="10"/>
    <text class="jf-title" x="33" y="93">1 · spiral-watcher</text>
    <text class="jf-sub" x="33" y="113">DISCOVERY</text>
    <line class="jf-line" x1="33" y1="126" x2="262" y2="126"/>
    <text class="jf-text" x="33" y="154">• scans tracked repos</text>
    <text class="jf-text" x="33" y="178">• files GH issue + Jira mirror</text>
    <text class="jf-text" x="33" y="202">• labels: watcher, triage</text>
    <text class="jf-text" x="33" y="226">• intake only, never executes</text>
  </g>

  <g>
    <rect class="jf-card jf-card-public" x="316" y="60" width="265" height="220" rx="10"/>
    <text class="jf-title" x="334" y="93">2 · GitHub issue #N</text>
    <text class="jf-sub jf-sub-public" x="334" y="113">PUBLIC SYSTEM OF RECORD</text>
    <line class="jf-line" x1="334" y1="126" x2="563" y2="126"/>
    <text class="jf-text" x="334" y="154">• body · labels · history</text>
    <text class="jf-text" x="334" y="178">• full public discussion</text>
    <text class="jf-text" x="334" y="202">• linked PRs · CI · reopen</text>
    <text class="jf-text" x="334" y="226">• canonical OSS visibility</text>
    <text class="jf-muted" x="334" y="262">never hidden in Jira</text>
  </g>

  <g>
    <rect class="jf-card jf-card-private" x="617" y="60" width="265" height="220" rx="10"/>
    <text class="jf-title" x="635" y="93">3 · Jira SPR-N</text>
    <text class="jf-sub jf-sub-private" x="635" y="113">PRIVATE PRIORITIZATION</text>
    <line class="jf-line" x1="635" y1="126" x2="864" y2="126"/>
    <text class="jf-text" x="635" y="154">• full-context mirror</text>
    <text class="jf-text" x="635" y="178">• PO: priority · rank · Ready</text>
    <text class="jf-text" x="635" y="202">• auto-ready fast lane (low-risk)</text>
    <text class="jf-text" x="635" y="226">• Ready + rank → GH label</text>
    <text class="jf-muted" x="635" y="262">context stays in GH</text>
  </g>

  <line class="jf-arrow" x1="287" y1="170" x2="310" y2="170"/>
  <line class="jf-arrow jf-arrow-both" x1="588" y1="170" x2="611" y2="170"/>

  <path class="jf-link-accent" d="M630 280 V330 H217 V344"/>
  <text class="jf-muted" x="420" y="323" text-anchor="middle">Ready gate: agent-ready label + Jira rank</text>

  <g>
    <rect class="jf-card" x="15" y="350" width="405" height="200" rx="10"/>
    <text class="jf-title" x="33" y="383">4 · issue-agent</text>
    <text class="jf-sub" x="33" y="403">EXECUTION GATE</text>
    <line class="jf-line" x1="33" y1="416" x2="402" y2="416"/>
    <text class="jf-text" x="33" y="444">• picks Next Up only · rank order</text>
    <text class="jf-text" x="33" y="470">• one ticket at a time, serially</text>
    <text class="jf-text" x="33" y="496">• isolated worktree per issue</text>
    <text class="jf-text" x="33" y="522">• ignores the triage backlog — no FIFO flood</text>
  </g>

  <g>
    <rect class="jf-card jf-card-public" x="480" y="350" width="405" height="200" rx="10"/>
    <text class="jf-title" x="498" y="383">5 · PR + CI + merge</text>
    <text class="jf-sub jf-sub-public" x="498" y="403">DELIVERY</text>
    <line class="jf-line" x1="498" y1="416" x2="867" y2="416"/>
    <text class="jf-text" x="498" y="444">• branch · PR · CI · merge only when green</text>
    <text class="jf-text" x="498" y="470">• public issue comments · close when shipped</text>
    <text class="jf-text" x="498" y="496">• writes In Progress → Done + PR link to Jira</text>
  </g>

  <line class="jf-arrow" x1="427" y1="450" x2="474" y2="450"/>

  <path class="jf-link-accent" d="M850 350 V286"/>
  <text class="jf-muted" x="646" y="302">6 · writeback → Jira</text>
  <text class="jf-muted" x="646" y="320">status + PR link</text>
  <text class="jf-muted" x="646" y="338">comments on public GH issue</text>

  <text class="jf-muted" x="450" y="578" text-anchor="middle">GitHub is public and canonical; Jira is the private prioritization lens with a full-context mirror.</text>
</svg>
<figcaption>Figure 1 — Ways of working: creation, prioritization, gated execution, and status writeback.</figcaption>
</figure>

1. **spiral-watcher files a public issue.** A finding becomes a GitHub issue with `watcher` and
   `triage` labels — visible to everyone, but not yet runnable by issue-agent. The watcher is
   **Jira-taxonomy aware**: at creation time it (or the bridge, in the same step) classifies the
   finding and files the mirrored Jira ticket correctly —
   - one category chosen by the seam the change lands in (see [Choosing a category](#choosing-a-category)),
     carried as the `[CATEGORY]` summary prefix;
   - the right issue type — `Story` for new work, `Bug` for broken behaviour;
   - the ticket linked under the correct category **epic**;
   - `github` + `gh-<number>` provenance labels and the priority mapped from the GitHub labels.

   A ticket created without a valid category, type, or epic link is itself flagged as drift and
   repaired by the reconcile sweep — the backlog never accumulates mis-filed tickets.
2. **GitHub ↔ Jira stay in sync.** The bridge mirrors full context into Jira (title, body, labels,
   comments, PR links). The PO works in Jira; comments made there are posted back on the public
   issue by a bot, so the conversation stays public.
3. **Jira sets the gate, with a fast lane.** When the PO ranks a ticket and moves it to `Next Up`,
   the bridge writes the priority/rank and the `agent-ready` label onto the GitHub issue. Low-risk,
   well-scoped tickets can enter through an auto-ready fast lane (from the auto-triage rollout,
   staged silent → draft → auto), while the PO keeps priority, rank, and veto over everything.
4. **issue-agent executes ready work one ticket at a time.** It consumes issues carrying
   `agent-ready` — **only from the `Next Up` lane, never from the backlog** — highest Jira rank
   first, **serially: one ticket in flight at a time**, exactly as it works today, with an isolated
   worktree per issue. issue-agent also **owns the lane transitions**: it moves the ticket to
   `In Progress` when it starts, and moves it to `Done` only when the
   [Definition of Done](#definition-of-done) checklist is fully met — only then does it pick the
   next ticket.
5. **Delivery writes back.** PR/CI/merge updates the public issue and writes `In Progress` →
   `Done`, the PR link, and comments back to Jira. The issue closes only when completely shipped.

**Throughput.** The slow path is intentionally serial: issue-agent works **one ticket at a time**,
highest rank first, and only after a ticket reaches `Done` does it pick the next one. What keeps
this fast is not parallelism but the gates ahead of it — the auto-ready fast lane keeps `Next Up`
stocked, and a clean `Done` writeback frees the agent immediately for the next ticket. If the PO
ever wants more throughput, the lever is adding issue-agent capacity (one process per lane slice),
not batching work into an unordered flood.

| Concern | Owner | Sync direction |
|---|---|---|
| Issue content, public discussion, history, PR/CI | **GitHub** | canonical; mirrored into Jira |
| Priority, rank, sprint, epic, Ready decision | **Jira** | pushed to GitHub as `agent-ready` + rank (manual Ready + auto-ready fast lane for low-risk work) |
| PO comments in Jira | **Jira → GitHub** | bridge bot posts on the public issue |
| Execution status, PR links, Done | **GitHub → Jira** | issue-agent writes back |
| Reopen event | **Both** | syncs to the other side (see Figure 2) |

## Keeping GitHub and Jira in sync — drift is a bug, not a state

The two systems are critical to each other's correctness, so the bridge is designed so that drift
**cannot persist silently**:

1. **Single-writer rule per field.** Each field has exactly one owner (table above). Writes only ever
   flow from the owner to the mirror, so two systems never fight over the same field.
2. **Durable event queue.** Every sync action is an event persisted before it is applied, retried
   with backoff until acknowledged. A crash, rate limit, or outage delays sync — it never loses it.
3. **Idempotent writes.** Every operation is keyed by the issue↔ticket pair plus a change id, so
   replays after retries or redeploys never duplicate comments, labels, or transitions.
4. **Continuous reconcile sweep.** A periodic full-scan diffs every GitHub issue against its Jira
   mirror — state, labels, status, epic link, priority/rank. Any mismatch: (a) emits a **drift
   alert**, and (b) is auto-repaired from the field owner's side. GitHub always wins for content;
   Jira always wins for priority/epic.
5. **Immutable link.** The `gh-<number>` ↔ `SPR-<n>` mapping is stored on both sides and verified on
   every sweep. A missing or duplicated mirror is itself a drift alert.
6. **Startup catch-up.** On boot the bridge replays the event log and runs one reconcile sweep, so
   downtime can never leave permanent drift.
7. **No acting on stale state.** If an issue↔ticket pair is flagged out of sync (or drift is older
   than a small grace window), issue-agent **refuses to pick it up** until the sweep repairs it —
   the agent never works from a mirror that is known to be wrong.

A drift alert unresolved beyond the grace window escalates to the PO. Sync health itself is the
first thing the bridge monitors.

## Reopening after an incident — Jira ↔ GitHub sync

<figure class="jira-flow">
<svg class="jf-svg" viewBox="0 0 900 840" role="img" aria-labelledby="jf-reopen-title jf-reopen-desc" xmlns="http://www.w3.org/2000/svg">
  <title id="jf-reopen-title">Reopening after an incident: either Jira or GitHub can reopen, and the bridge syncs both sides</title>
  <desc id="jf-reopen-desc">A delivered issue and ticket are Done on both sides. When an incident or regression is found, either a public GitHub reopen or a Jira reopen triggers the sync bridge. The bridge reopens the other side, clears stale agent labels, keeps the same link, and re-arms the Ready gate so the product owner re-prioritizes before issue-agent reworks the same issue.</desc>
  <defs>
    <marker id="jf-b-gray" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0 0 L10 5 L0 10 z" class="jf-arrowhead"/></marker>
    <marker id="jf-b-bad" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0 0 L10 5 L0 10 z" class="jf-arrowhead jf-arrowhead-bad"/></marker>
    <marker id="jf-b-accent" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0 0 L10 5 L0 10 z" class="jf-arrowhead jf-arrowhead-accent"/></marker>
  </defs>

  <g>
    <rect class="jf-card jf-card-public" x="15" y="50" width="400" height="105" rx="10"/>
    <text class="jf-title" x="33" y="84">GitHub issue #N</text>
    <text class="jf-sub jf-sub-public" x="33" y="104">PUBLIC · DELIVERED</text>
    <text class="jf-text" x="33" y="134">closed · PR merged · public thread kept</text>
  </g>
  <g>
    <rect class="jf-card jf-card-private" x="485" y="50" width="400" height="105" rx="10"/>
    <text class="jf-title" x="503" y="84">Jira SPR-N</text>
    <text class="jf-sub jf-sub-private" x="503" y="104">PRIVATE · DONE</text>
    <text class="jf-text" x="503" y="134">Done · linked PR · delivery history</text>
  </g>
  <line class="jf-arrow2-both" x1="446" y1="102" x2="479" y2="102"/>
  <circle class="jf-badge" cx="462" cy="102" r="14"/>
  <text class="jf-badge-text" x="462" y="106" text-anchor="middle">1</text>

  <g>
    <rect class="jf-card jf-card-bad" x="250" y="190" width="400" height="68" rx="10"/>
    <text class="jf-title" x="450" y="219" text-anchor="middle">Incident / regression found</text>
    <text class="jf-muted" x="450" y="243" text-anchor="middle">after delivery — same capability, issue or ticket</text>
  </g>
  <path class="jf-link-bad" d="M350 258 L215 294"/>
  <path class="jf-link-bad" d="M550 258 L685 294"/>

  <g>
    <rect class="jf-card jf-card-public" x="15" y="300" width="400" height="125" rx="10"/>
    <text class="jf-title" x="33" y="334">Trigger A — GitHub reopen</text>
    <text class="jf-sub jf-sub-public" x="33" y="354">PUBLIC SIDE</text>
    <text class="jf-text" x="33" y="384">reporter or maintainer reopens #N</text>
    <text class="jf-text" x="33" y="410">public history continues in place</text>
  </g>
  <g>
    <rect class="jf-card jf-card-private" x="485" y="300" width="400" height="125" rx="10"/>
    <text class="jf-title" x="503" y="334">Trigger B — Jira reopen</text>
    <text class="jf-sub jf-sub-private" x="503" y="354">PRIVATE SIDE</text>
    <text class="jf-text" x="503" y="384">PO or team moves Done → Next Up</text>
    <text class="jf-text" x="503" y="410">ticket stays linked to #N</text>
  </g>

  <g>
    <rect class="jf-card" x="15" y="480" width="870" height="140" rx="10"/>
    <text class="jf-title" x="450" y="514" text-anchor="middle">Reopen sync bridge</text>
    <text class="jf-sub" x="450" y="534" text-anchor="middle">BIDIRECTIONAL · SAME ISSUE LINK</text>
    <text class="jf-text" x="38" y="565">A · Jira reopen → GitHub #N reopened; public thread restored</text>
    <text class="jf-text" x="38" y="590">B · GitHub reopen → Jira Done → Backlog; PO notified</text>
    <text class="jf-text" x="38" y="615">both · clear stale agent-run/agent-ready; keep the link</text>
  </g>

  <path class="jf-arrow2" d="M215 425 V455 H360 V476"/>
  <circle class="jf-badge" cx="287" cy="455" r="15"/>
  <text class="jf-badge-text" x="287" y="459" text-anchor="middle">2</text>
  <path class="jf-arrow2" d="M685 425 V455 H540 V476"/>
  <circle class="jf-badge" cx="612" cy="455" r="15"/>
  <text class="jf-badge-text" x="612" y="459" text-anchor="middle">3</text>

  <path class="jf-arrow2-accent" d="M450 620 V662"/>
  <circle class="jf-badge" cx="450" cy="642" r="15"/>
  <text class="jf-badge-text" x="450" y="646" text-anchor="middle">4</text>

  <g>
    <rect class="jf-card jf-card-public" x="15" y="666" width="870" height="150" rx="10"/>
    <text class="jf-title" x="450" y="700" text-anchor="middle">Both sides reopened · gate re-armed</text>
    <text class="jf-text" x="38" y="732">GitHub #N: reopened · triage label · public discussion active</text>
    <text class="jf-text" x="38" y="758">Jira SPR-N: Backlog (reopened) · PO re-ranks, marks Ready → agent-ready</text>
    <text class="jf-text" x="38" y="784">issue-agent reworks the same issue → new PR → Done syncs both sides</text>
  </g>
</svg>
<figcaption>Figure 2 — Incident reopen: either side starts the reopen, the bridge syncs both, and the Ready gate re-arms.</figcaption>
</figure>

1. **Delivered on both sides.** When the issue closes after merge, Jira is `Done` and the public
   GitHub thread and PR history stay intact.
2. **An incident is found later.** A public reporter reopens the GitHub issue (Trigger A), or the
   PO/team moves the Jira ticket out of `Done` (Trigger B).
3. **The bridge syncs the other side.** Jira reopen reopens the GitHub issue and restores its
   public thread; GitHub reopen moves Jira back to `Backlog` (the Ready gate re-arms — the PO re-ranks it) and notifies the PO.
4. **The gate re-arms.** Stale `agent-run`/`agent-ready` labels are cleared and the same
   issue/ticket link is kept. issue-agent does **not** auto-run: the PO re-ranks and moves the
   ticket to Ready again, then `agent-ready` lets issue-agent rework the same issue and sync the
   new PR and final `Done` back to Jira.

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

Fifteen categories. Each is an epic in the backlog.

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
| `[INVESTIGATION]` | Investigation | Research, spikes, root-cause analysis, forensic audits, diagnostics before implementation | `Investigation` (`SPR-1799`) |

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

The original issue link, state, open date, and label list are kept in each ticket's description footer as a hyperlinked `Github Source: issue #<number>` line.

## Workflow — four lanes

The board has four lanes, and the factory dashboard mirrors them exactly:

```text
Backlog → Next Up → In Progress → Done
```

| Lane | Dashboard | Meaning | Who moves a ticket in |
|---|---|---|---|
| `Backlog` | — (not scheduled) | Unscheduled intake, mirrored from GitHub. No queue entry, no run. **Not visible to issue-agent.** | bridge (on import) / issue-agent (queue drop) / PO |
| `Next Up` | **Queue · N waiting** | The ticket's issue holds a **waiting job** in the factory queue. The **only** lane issue-agent may pick from. | issue-agent (on enqueue + startup reconcile) / PO (rank + Ready) |
| `In Progress` | **Running now** | An issue-agent worker is **actively on it right now** (`agent-run` label set). A finished run whose PR is still open also stays here until the merge writeback sends the ticket to `Done`. | **issue-agent** (when the job starts) |
| `Done` | run history | Shipped. Every [Definition of Done](#definition-of-done) checkbox passes. | **issue-agent** (writeback) |

Rules:

- **The dashboard is the lane truth.** A ticket's lane is derived from the factory queue, never
  hand-maintained:
  - a job enters the queue → the ticket moves to `Next Up`;
  - the job starts (the dashboard's **Running now**) → `In Progress`;
  - the run finishes with the DoD met → `Done`;
  - a run fails or the DoD check fails → back to `Next Up` (it stays in / returns to the queue);
  - a queued job is removed from the dashboard → `Backlog`.
- **Queue == `Next Up`; Running now == `In Progress`.** If the two disagree, the lane mirror is
  broken — fix the sync, never hand-move tickets to hide it.
- **One waiting job per issue.** A second event for an issue that is already queued or running is
  dropped (`queue_duplicate_drop`); the queued run fetches the issue and its comments live at
  spawn, so nothing is lost.
- **A stale queued job never reopens `Done`.** Enqueue-time writes and the startup lane reconcile
  both skip tickets already in `Done`; only the reopen flow (Figure 2) moves shipped work back.
- **New tickets start in `Backlog`.** Jira's workflow default for SPR is `Next Up`, so the bridge
  files a freshly mirrored ticket into `Backlog`; only a queued job promotes it to `Next Up`.
- **Startup reconcile.** On boot the runner reconciles the durable queue into Jira: every waiting
  job's ticket becomes `Next Up`, the running job is left in `In Progress`. A restart, a crash
  mid-run, or a bulk board edit cannot leave queued work outside the lane the bridge arms from.
- **issue-agent picks from `Next Up` only.** It never pulls from the backlog — a backlog ticket has
  no `agent-ready` label and no rank, and the picker ignores it (no FIFO flood).
- **issue-agent works serially, one ticket at a time.** It takes the highest-ranked `Next Up`
  ticket, finishes it to `Done`, and only then picks the next one — exactly as it runs today.
- **issue-agent owns the lane transitions** between `Next Up` → `In Progress` → `Done`:
  - moves the ticket to `In Progress` the moment it claims the issue;
  - moves it to `Done` **only when every DoD criterion is met** — tests green, documentation and
    features-page entry shipped, work merged to `master`, GitHub issue closed;
  - if the DoD check fails after work starts, the ticket goes **back to `Next Up`** with a comment
    explaining what is missing; it never sits in a half-done state.
- The PO never hand-moves tickets an agent is executing; the PO's lever is ranking and the
  `Next Up` gate, plus the reopen flow above.
- **Investigation tickets are exempt from Jira ↔ GitHub sync.** Tickets under the `Investigation`
  epic (`SPR-1799`) live in Jira without requiring a GitHub issue or `gh-<number>` label. The bridge
  must not create, arm, label, transition, close, or comment on their GitHub side in either
  direction. A Jira Investigation ticket may later gain a corresponding GitHub issue, but not
  necessarily at creation; that link is not managed by the automatic sync.

The epic link is how you slice the backlog and `Next Up` lanes by category.

## Filing checklist

1. Pick the category by the seam the change lands in.
2. Prefix the summary: `[CATEGORY] <title>`.
3. Set the type: `Story` for new work, `Bug` for defects.
4. Link the epic for that category.
5. For imported GitHub work, keep `github` + `gh-<number>` labels so the source stays traceable.

## Current inventory

Snapshot of 2026-12-21 19:45 UTC. The factory files tickets continuously, so the counts move;
the **lane contract** below is what stays true.

- **15 epics**: the 14 category epics `SPR-14`–`SPR-27` plus `Investigation` (`SPR-1799`).
- **1,941 tickets**: 1,925 Stories, 15 Epics, 1 Subtask. There is no `Bug` issue type in the
  project yet, so bug-labeled GitHub issues are mirrored as Stories until it is enabled.
- **Provenance**: every imported ticket carries `github` + `gh-<number>` labels; 1,757 tickets
  are linked to a GitHub issue in the bridge state.
- **Lanes** (exactly the dashboard's view):
  - `Backlog` **1,586** — unscheduled intake, nothing waiting or running;
  - `Next Up` **167** — the 167 unique issues holding a waiting job in the factory **Queue**
    (the 374 raw queue entries that existed before the lane sync were 182 unique issues; 14 of
    those jobs reference tickets already `Done` and were left in `Done`, and one was running);
  - `In Progress` **2** — the job on **Running now** plus one PR awaiting merge;
  - `Done` **186** — shipped.
- **37 tickets** carry a `bug` GitHub label; they are imported as `Story` until the `Bug` type is
  added in Project settings → Issue types.

### Standard cross-reference

Every GitHub-mirrored Jira ticket keeps a hyperlinked source line in its description footer, with the issue number as the link text — never a bare URL:

```markdown
Github Source: [issue #133](https://github.com/masoudghanbarii/spiral/issues/133)
```

The matching GitHub issue carries the reverse link:

```markdown
**Jira:** [SPR-82](https://spiralfactory.atlassian.net/browse/SPR-82)
```
