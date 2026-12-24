---
issue: 149
pr: 273
area: runs
status: shipped
date: 2026-12-14
---
# Post-run agent chat sessions

After an automation finishes, the agent can open a chat session bound to
that run, exchange user/agent turns and close the conversation — every
step lands as trace spans, and none of it moves the work item's folded
state or its run bookkeeping. A session opens only on a completed run,
one stands per run until closed (repeating is refused, fresh after the
close), and the dashboard lists and reads each session's turns through
`GET /api/sessions` and `GET /api/sessions/{id}` while driving the
conversation with `POST /api/sessions/open`, `/turn` and `/close`.
