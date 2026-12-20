---
issue: 308
pr: 2051
area: core
status: shipped
date: 2026-12-19
---
# LLM profiles with collision-safe names

Spiral keeps LLM profiles — a name, a model identifier, a base URL and an
API key reference — in its own store. Onboarding a model whose derived
name already belongs to another profile never overwrites it: the new
profile resolves to a unique suffixed name (the base trimmed so the
result never exceeds 64 characters), while the first profile's base URL
and API key stay exactly as they were. Re-editing a profile keeps its
own name rather than suffixing against itself. The daemon's fallback
chain references profiles by their resolved names, and the run walks the
entries those profiles resolve to.
