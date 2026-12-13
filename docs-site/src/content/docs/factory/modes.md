---
title: Modes and promotion
description: Every acting capability runs off, shadow or on, promoted only by green decisions.
---

`factory/factory.toml` defines the `[modes]` table:

| Mode | Meaning |
| --- | --- |
| `off` | Does nothing |
| `shadow` | Computes and records, acts on nothing |
| `on` | Acts fully |

| Capability | Role |
| --- | --- |
| `verify` | The independent verification of builder work |
| `release` | Cutting releases |
| `rollback` | Automated rollback decisions |
| `improve` | Opening factory improvement issues |
| `intake` | The Rust webhook intake replacing the Python daemon |
| `delivery` | The delivery-quality sweep — per-issue Delivery Quality Score (DQS) |

## Promotion

A capability is promoted only by `n` consecutive green shadow decisions (the `[promotion].after` count). Shadow-first is the staged-cutover rule: never act on the first green run.

## The delivery-quality mode

`delivery = "on"` additionally opens one idempotent improvement issue per failed delivery gate (the gap-to-improvement loop). `shadow` reports the gaps on stderr and appends spans only.
