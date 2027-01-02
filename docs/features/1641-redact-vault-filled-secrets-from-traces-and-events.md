---
issue: 1641
pr: 6882
area: runs
status: shipped
date: 2027-01-02
---
# Redact vault-filled secrets from traces, streamed events, and captures

Spiral now scrubs concrete values injected into an agent run's environment from trace spans before they reach append-only JSONL files, from streamed events and failure logs, and from dashboard JSON and WebSocket responses served by `spiral serve`, including secrets in titles and URLs and truncated or percent-, HTML-, JSON- and base64-encoded forms. Screenshot or frame captures are refused with a neutral refusal span while a run holds filled secrets, and secrets shorter than the minimum length are refused injection with a value-free audit entry in the daemon log.
