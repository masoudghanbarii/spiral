---
title: Glossary
description: The factory's vocabulary, one term per row.
---

| Term | Definition |
| --- | --- |
| Work item | `owner/repo#issue` — the unit every span belongs to |
| Span | One recorded fact (webhook, run, CI, verdict, release, probe), with a source and a timestamp |
| Factory target | A watched repo with its default branch, release posture and CD flag |
| Mode | The acting stage of a capability: `off` / `shadow` / `on` |
| Promotion | Turning a capability `on` after N consecutive green shadow decisions |
| Cooldown | Per-issue seconds between two agent runs |
| Hourly cap | The maximum agent runs per hour across the fleet |
| Trusted author | A login allowed to start or steer work (ADR-0001 D13) |
| Daemon marker | The anti-loop HTML comment in every agent's issue comment |
| DQS | Delivery Quality Score — 0-10 over the five delivery gates |
| `deployed` marker | The tag the release pipeline moves after a verified delivery |
| Factory version | The factory definition hash stamped on every span |

Sources: ADR-0001, the daemon reference snapshot, issues #40 and #91-#93.
