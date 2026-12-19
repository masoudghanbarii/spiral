---
issue: 282
pr: 1138
area: fleet
status: shipped
date: 2026-12-17
---
# Runner fleet management: classified API errors, credential lifecycle, version registry, declarative factory automation

The fleet's edges now fail honestly and manage themselves. Any endpoint
that is handed a malformed item reference answers the classified
not-found (404 `invalid_key`) instead of a bogus 400, and the WebSocket
handshake classifies `?item=` before the upgrade is written. Credentials
gained a lifecycle: auth kinds, renewal windows, generation pinning and
per-kind env pairs (`credproxy add-token --kind`), on a v2 store schema.
The runner image registry pins one canonical CLI version per deployment
target (`runner_images.json`), refuses a malformed manifest at startup,
and warns when the pin falls below a provider's catalog minimum. Factory
automation runs from declarative YAML documents: validated stages,
provenance-tracked imports behind a per-item approval gate, revert, and
release-aware enable.
