---
issue: 470
pr: 7380
area: factory
status: shipped
date: 2027-01-02
---
# Per-agent-profile secret scoping

Operators can now declare `secrets = [...]` on the default `[agent]` profile and per-target `agent` overrides in `factory.toml` to choose exactly which secret-store identifiers a profile's runs may access. Omitted lists follow a documented `none` default (no secrets) and explicit lists always override it; unknown identifiers are rejected at load time and daemon startup. At run time the daemon injects only the scoped secrets into the agent environment, records their identifiers (never values) as `secret_scope` on run spans, and surfaces effective scopes, excluded secrets and prominent scoped-down indicators in the dashboard factory secret scopes panel, `GET /api/factory/secrets` and `spiral factory secrets`.
