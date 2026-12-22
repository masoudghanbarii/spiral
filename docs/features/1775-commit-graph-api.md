---
issue: 1775
pr: 2853
area: runs
status: shipped
date: 2026-12-21
---
# Read-only commit graph endpoint: `GET /api/items/<item>/graph`

A work item's worktree can now be read as a bounded commit graph over the
serve JSON API: the route resolves the item's checkout from `local.toml`,
picks its newest `wt/issue-<N>-*` worktree, and returns that worktree's
commits — hash, short hash, and parent hashes — in one JSON response. The
read is server-side ref-filtered (only the item's own `opencode/…` branch
namespace), capped at 512 records and 2 MiB, and terminates every revision
list with `--` so a file named `HEAD` can never hijack a revision. Truncation
is honest: a cut record is dropped and counted, the true total rides along
(nullable — never guessed), and a `+` marker says more history exists; the
response carries the `graph.v1` capability flag so older clients degrade
gracefully instead of erroring on an unknown endpoint.