---
issue: 1595
pr: 000
area: fleet
status: shipped
date: 2026-12-23
---
# Owner-side work item title editing with rename RPC and inline fleet editing

Owners can now rename a work item: `POST /api/runs/{item}/rename` (and the
`/api/v1/` and `/api/items/` spellings) takes a new title, the actor kind
(`owner` or `bot`, required — never guessed), and the `expected_revision` the
editor read; a stale revision is refused with a 409 conflict and the current
revision. The rename appends a `title_renamed` span recording the title, the
previous title, and the actor/operator provenance, and the item's revision
advances; the fold consumes the span as a state no-op, so lifecycle states and
replays are preserved while the new title is served by `/api/items` and the
fleet view. In the egui fleet view, double-clicking a row opens an inline title
editor; a conflict keeps the draft and reopens the editor, and the success
toast confirms the rename.
