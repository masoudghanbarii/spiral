---
issue: 163
pr: 000
area: factory
status: shipped
date: 2026-12-20
---
# Config diff and merge: the release defaults against the local configuration

`spiral factory config-diff` compares the release's default configuration
(`factory/factory.toml`) with the user's local configuration
(`$SPIRAL_HOME/local.toml`) and prints every divergence — added, removed or
changed — as one classified line per dotted key, so a moved default, a
dropped knob or a forgotten override is visible instead of silently
misconfiguring the run. `spiral factory config-merge` writes the local values
on top of the defaults: every customization preserved, every default the local
file lacks filled in, tables filled key by key at every depth.