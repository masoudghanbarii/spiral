# Workflow `uses:` pin audit (issue #362, deliverable 4)

The CI/CD workflows reference actions by mutable tag (`@v7`, `@v4`,
...). A tag can be re-pointed at any commit by its upstream maintainer
— a supply-chain risk for release runs. This report records the
immutable commit SHA each baselined mutable ref resolved to, so a
reviewer can see exactly what the tag meant when it was baselined
(`scripts/workflow_pin_baseline.txt` lists the allowed entries;
`scripts/check_workflow_pins.py` enforces that every entry has a
resolution recorded here).

Resolved with `gh api repos/<repo>/commits/<tag> --jq .sha` on
2026-12-20.

## Baseline: mutable tag → resolved SHA

| Ref | Resolved commit SHA | Used in |
| --- | --- | --- |
| `actions/checkout@v7` | `3d3c42e5aac5ba805825da76410c181273ba90b1` | ci.yml, docs.yml, guard.yml, release.yml, stable.yml |
| `actions/setup-python@v7` | `6d4fd22b20465ccc0f7354476588e8df7c9ca0e0` | ci.yml |
| `actions/cache@v6` | `55cc8345863c7cc4c66a329aec7e433d2d1c52a9` | ci.yml |
| `actions/upload-artifact@v7` | `cf430e030ddbb5b0abf93d22962f4752f3646cd9` | ci.yml |
| `actions/setup-node@v7` | `8fccf151e3ba8038c300f83b40c8fd1e94f9c5ce` | docs.yml |
| `peaceiris/actions-gh-pages@v4` | `84c30a85c19949d7eee79c4ff27748b70285e453` | docs.yml |

## Migration path

The end state is every `uses:` pinned to a full commit SHA in the
workflow files themselves; when that happens, delete the corresponding
baseline entry (the check fails on stale entries) and this report
becomes the historical record. Branch-like refs (`@main`, `@master`,
`@latest`) are never acceptable and fail the check regardless of the
baseline.
