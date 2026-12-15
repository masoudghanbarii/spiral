---
issue: 255
pr: 503
area: runs
status: shipped
date: 2026-12-14
---
# Chat action classes and confirmation gates

A post-run chat session can request real actions, and every request now
answers to a privilege class — read-only talk flows freely, proposals and
executions need a human's confirmation first. A confirmation covers one
tool at one class, is spent by the single dispatch it arms, and expires
in ten minutes, so a held answer releases instead of deadlocking the
conversation. A claimed class is only ever a floor (the backend may
raise, never lower), a replayed request reanswers its original receipt
while a reused id with a different payload is refused, and a closing
reply never repeats the last tool call's text — none of it moves the
work item. The serving and run edges got the matching hardening: bounded
socket deadlines on request parsing and capped child-output capture.
