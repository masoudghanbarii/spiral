---
issue: 254
pr: 515
area: runs
status: shipped
date: 2026-12-14
---
# portable model dispatch with priority fallback and route resolution

What a run walks is not the raw `models.chain` the factory declares but
its resolution (one pure planner, `spiral_core::model_fallback`, shared
by validation and the runner): every entry funded by the new
`models.routes` table (`provider → subscription`/`hosted`/`byok`; an
unnamed provider is hosted, the empty entry the builder default) and
the legacy bare names resolved through the new `models.aliases`
(history tolerated). The plan keeps every model once, in chain order;
an explicit selection (`--model <text>`) is the whole plan, and a
selection resolving to nothing is one named error, never a silent
fallback. Every resolution problem is a `factory check` validation
error; definitions without the new tables export exactly the old
shape. `spiral models plan [--root <dir>]` prints one JSON line
(`{"ok", "version", "explicit", "plan"}`), or `{"ok": false, "errors"}`
at exit 2; the committed factory declares its real routes.
