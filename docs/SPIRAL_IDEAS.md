# Spiral ideas - transferred from the original spiral (2026-12-09)

The original `masoudghanbarii/spiral` ("Spiral - AI co-founder built for agents
and loops", published on npm) is retired as a name; its concept corpus moved
here before the rename. User decision, 2026-12-09: *"get the ideas from
original spiral and put it in the software factory and then drop the spiral
repo and rename the new software factory to Spiral."*

## The transfer map - concept → feature here

| # | Spiral concept | Becomes in this repo |
|---|---|---|
| 1 | TUI session sidebar (sessions ● running / ○ connected + search) | Fleet sidebar: agents as first-class entities, status glyphs, filter by repo/issue/lifecycle |
| 2 | Agent Hub (live subagent viewer - from the harness comparison) | The core thesis: this dashboard IS the Agent Hub generalized to the whole fleet (7 repos + the issue-agent daemon) |
| 3 | Swarm messaging (DM/broadcast between agents, 📨) | Inter-agent messages as timeline events per run on the lifecycle view |
| 4 | Hill-climbing loop (iterations, "Goal achieved?" checkpoints, loop limits) | Run records carry iteration/loop stats; goal-check ticks + loop-limit warnings alongside ship D's watchdog |
| 5 | Multi-session groups sharing context | Grouping model: repo → issue → run → session chains; shared-context indicators |
| 6 | Master Feature Inventory (harness comparison of opencode / oh-my-pi / openclaw / jcode) | The research corpus (`docs/spiral-legacy/master-comparison*.md`) - the dashboard's feature vocabulary + roadmap tracker |
| 7 | Status glyph language (● ○ ✦ ⚡ ✓) | Same icon vocabulary for the web dashboard + any CLI output |
| 8 | Loop discipline fixes (bounded iterations, "stop re-reading files", frozen sidebar) | UI hygiene inherited: bounded polling (5s fetch, no reactive loops), frozen layout regions, bounded iteration counters |

## Thesis

> Spiral (original) was the loop **engine**; Spiral (here) is the loop's
> **mission control** - the observatory that watches any loop-running fleet:
> queued → in-flight → finished, who is assigned, and whether the loop is
> healthy.

## What physically moved

- `docs/spiral-legacy/master-comparison*.md` + `discussions-setup.md` - the
  full research corpus (source-level analysis of the four harnesses)
- `docs/spiral-legacy/spiral-logo.png` - the original logo (kept for lineage)

The original repo remains on GitHub under `masoudghanbarii/spiral-archived`
(content + git history preserved; the npm package `spiral` on the npm registry
is untouched by any of this). Nothing was deleted.
