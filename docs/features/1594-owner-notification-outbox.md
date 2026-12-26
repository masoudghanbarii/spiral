---
issue: 1594
pr: 3410
area: delivery
status: shipped
date: 2026-12-23
---
# Owner notification delivery with a durable shared outbox

Spiral can now notify its owner over the channels they pair - a Feishu
group webhook or a Telegram bot - with a durable outbox that guarantees
each notification posts exactly once even across dispatcher crashes and
restarts. The `spiral outbox` CLI enqueues, dispatches and inspects
notifications (off/shadow/on modes), and the loopback dashboard shows
pending, sent and dead-letter counts with per-item delivery history.
