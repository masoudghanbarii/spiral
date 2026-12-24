---
issue: 1579
pr: 3416
area: ui
status: shipped
date: 2026-12-24
---

# Sleep-state visuals for parked and sleeping workspaces

Parked workspaces read as *asleep* at a glance: the glyph is a moon (`🌙`)
and the whole row — glyph, title, meta and state label — drops to one flat
55 % opacity (`kit::SLEEP_DIM`), applied once on the row div so it never
compounds down the children. `state_parts()` returns the dim flag, so
glyph, label and dim flip in the same fold and the same render pass: no
stale `⚡` frame, and waking removes all three at once. `Failed`,
`RolledBack` and `Interrupted` keep `⚡` and the bright `ERROR` treatment —
sleeping plus failing stays attention-bright; only `Parked` dims.

`spiral-core::app::glyph()` splits `Parked` into its own `🌙` arm;
`StateGroup::Attention` still drives counts, filtering and fleet urgency —
only the painted glyph is the moon. The gallery gains a parked badge and a
dimmed parked row for the snapshot gate. The exported frame `fleet.html`
draws `⚡ parked`; issue #1579 governs the sleep paint (Kite re-export is a
separate change; see PR Decisions).
