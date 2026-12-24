<!-- Pull request template. Keep it short: the checks read the body. -->

## What changed

<!-- One short paragraph: the outcome for the user. -->

## Checklist

- [ ] Tests cover the new behavior (CI runs the full suites on this PR).
- [ ] `scripts/ci.sh fast` passes locally.
- [ ] Feature record: added `docs/features/<issue>-<slug>.md` and ran
      `scripts/gen_capabilities.py` — **or** this change has no user-visible
      effect, stated below.
- [ ] `no-feature-record: <reason>` (delete this line when a record is added)

## UI changes (spiral-gpui only — otherwise delete this section)

<!-- One screen per PR. Name the Kite frame exactly as in docs/design/kite/README.md. -->

- **Kite frame:** `<!-- e.g. Settings — Spiral Agent -->`
- **Kite node id:** `<!-- from docs/design/kite/manifest.json -->`
- **Tier:** `<!-- Tier 1 / Tier 2 -->`

- [ ] Implemented from `docs/design/kite/frames/<file>.html` as drawn; no invented layout.
- [ ] Only token constants; no raw hex outside `theme.rs`.
- [ ] Only kit components; any new component is also in the gallery (same PR).
- [ ] At most one gold (primary / selection / focus / live) element in the view.
- [ ] Status uses glyph + label, never color alone.
- [ ] Attached: Kite `layer_render`, app screenshot at 1440×900, snapshot diff (≤ 0.5%).
- [ ] Any deviation has a comment on the Kite frame and owner approval (link it).

## Issue

Closes #
