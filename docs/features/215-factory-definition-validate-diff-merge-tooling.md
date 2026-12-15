---
issue: 215
pr: 548
area: factory
status: shipped
date: 2026-12-15
---
# The pipeline definition gets validate, diff and merge tooling

`spiral factory validate` checks the checkout's definition: every error names
its field path with a concrete example value, the parked sections (a table
configured while the mode that acts on it stands off) surface as warnings the
definition still passes with, and `--strict` turns warnings into failures.

`spiral factory diff --against <path>` compares the checkout's factory.toml to
a reference definition leaf-path by leaf-path — what the reference adds, drops
and changes, each with both values named — exiting 0 when the definitions
agree, 1 when they differ, 2 when a side cannot be read.

`spiral factory merge --against <path>` applies the reference's upgrades into
the local definition, keeping every local value: applied defaults, preserved
conflicts and local-only fields are all reported by path, and `--out
[--force]` writes the merged text to a file, never over an existing one except
deliberately. Merged output drops comments — review, then commit.
