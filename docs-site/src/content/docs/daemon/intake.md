---
title: The daemon intake
description: The nine gates a webhook passes before it becomes an agent run — now ported to Rust.
---

The Python `issue-agent` daemon gates every webhook through nine rules. The Rust `spiral intake` reproduces them 1:1 — the [daemon reference snapshot](https://github.com/masoudghanbarii/spiral/blob/master/docs/adr/0001/assets/daemon-snapshot/intake-rules.md) is the contract.

| Gate | Rule | Skip reason |
| --- | --- | --- |
| 1 | Repo is a factory target | `not_factory_target` |
| 2 | Action is subscribed for the event | `action_not_subscribed` |
| 3 | Delivery id seen before | `duplicate_delivery` (7-day ledger retention) |
| 4 | Sender is in `trusted_authors` | `untrusted_author` |
| 5 | An issue comment carries the daemon marker | `agent_self_comment` |
| 6 | The action is notify-only (logged, never run) | `notify_only` |
| 7 | The per-issue cooldown (420 s) has passed | `cooldown` |
| 8 | The hourly cap (10) is not reached | `hourly_cap` |
| 9 | The queue is not full (max pending) | `queue_full_drop` |

## Signature check (fail-closed)

`X-Hub-Signature-256` verified over the exact body bytes with HMAC-SHA256 and a constant-time comparison; a header without the `sha256=` prefix or a malformed digest is a rejection.

## Cadence lessons

The cooldown bounds frequency; it never dedupes content. A poisoned ledger row must skip the record, never kill the handler (the 2026-12-09 string-vs-float crash).
