---
title: Factory targets
description: The watched repos and their delivery posture.
---

`factory/factory.toml` carries the `[[target]]` tables. Machine-specific values (checkout paths, probe URLs) never belong here — they live in `$SPIRAL_HOME/local.toml`.

| Target | Default branch | Release | CD |
| --- | --- | --- | --- |
| `masoudghanbarii/spiral` | `master` | `tag` | — (the dashboard runs locally) |

Add one `[[target]]` per watched repo. Target fields: `repo`, `default_branch`, `release`, `cd` (whether the repo ships a deploy step), and optional `soak_paths`.
