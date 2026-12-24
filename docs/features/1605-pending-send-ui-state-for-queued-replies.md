---
issue: 1605
pr: 3097
area: core
status: shipped
date: 2026-12-23
---
# pending-send state for queued replies in the dashboard (#1605)

The local dashboard now tracks every reply it hands to the agent as a
pending record: it shows `sending`, folds to `confirmed` when the reply
lands, and marks a reply `failed` after a 30-second timeout. A failed or
timed-out reply can be retried by id without resending the ones already
in flight — one in-flight send per target at a time. The pending table is
served at `GET /api/pending_replies` alongside the existing endpoints.
