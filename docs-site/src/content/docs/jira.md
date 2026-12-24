---
title: Jira (retired)
description: Jira was Spiral's prioritization lens until 2026-12-22; the GitHub Projects board replaced it.
---

**Jira is retired.** Project SPR (board 2) stands read-only as a historical
record; no Jira↔GitHub sync runs anymore, and no Jira write happens from
anywhere in the product.

What replaced it — **the GitHub Projects board**
([Spiral Project](https://github.com/users/masoudghanbarii/projects/1/views/1)):

- board lanes (Backlog / Todo / In progress / In review / Done) are the
  queue, the work, and the delivery record — see
  [The project board](/spiral/board/);
- the Jira epics are **category labels** on the issues now (`RUNNER`,
  `STORE`, `SECURITY`, …), stamped at filing time and read for priority;
- the dispatch gate is a GitHub label (`agent-ready`), armed by
  `issue-agent/board_bridge.py` from the board.

The retired way of working (watcher → Jira mirror → Next Up → priority →
write-back) is preserved in the git history of this page and in Jira's own
data.
