# Spiral design tokens

Exported from the Kite design system **Spiral** (`2d4b92d2-c3f8-4647-8317-12961a584067`),
collection `Spiral`, mode `dark` only. 37 variables, 7 text styles.

The editable master is Kite; the repo's `design/tokens.json` is the codegen input and must match
this export. If they diverge, Kite wins and `design/tokens.json` is corrected in the same PR.

## Standing rules (from the Kite design system)

- **Gold means moving.** Gold `#FFC21A` is the only accent: one primary action, selection, focus or
  live element per view. Nothing decorative.
- **Dark only.** Surfaces step up in lightness, never hue. Flat, 1px hairline borders; shadow only
  on floating dialogs and menus.
- **Status is never color alone.** Glyph + label: `○ queued`, `● building` (gold), `● verifying` (info),
  `✓ merged` / `✓ released` (success), `⚡ parked` / `⚡ interrupted` (warning), `⚡ failed` (error).
- **Type.** Space Grotesk titles, Inter UI, JetBrains Mono code/IDs/logs. Body 14, label 12, caption 11.
- **Density.** 4px grid; list rows 32; controls 28/36/44; radius 4/8/12/16. Selected row = gold 14%
  wash + gold left edge. Focus = gold border + ring.
- **Voice.** Short, verbs first, no emoji in UI copy.
- **Tier rule.** Tier 1 frames are build spec; Tier 2/3 (billing, referrals, teams, cloud) are
  reference anatomy only.

## Color (21)

| Token | CSS variable | Value |
|---|---|---|
| color/ground | `--color-ground` | `#09090B` |
| color/surface1 | `--color-surface1` | `#0F0F12` |
| color/surface2 | `--color-surface2` | `#16161A` |
| color/surface3 | `--color-surface3` | `#1E1E24` |
| color/border | `--color-border` | `#2A2A31` |
| color/borderStrong | `--color-borderstrong` | `#34343C` |
| color/text | `--color-text` | `#F4F1EA` |
| color/textSoft | `--color-textsoft` | `#A8A59C` |
| color/textMuted | `--color-textmuted` | `#8A877E` |
| color/gold100 | `--color-gold100` | `#FFE08A` |
| color/gold300 | `--color-gold300` | `#FFD34D` |
| color/gold400 | `--color-gold400` | `#FFC21A` |
| color/gold500 | `--color-gold500` | `#F5A800` |
| color/gold600 | `--color-gold600` | `#CC8A00` |
| color/gold700 | `--color-gold700` | `#8F5F00` |
| color/gold900 | `--color-gold900` | `#3A2800` |
| color/onGold | `--color-ongold` | `#1A1200` |
| color/success | `--color-success` | `#4ADE80` |
| color/warning | `--color-warning` | `#FB923C` |
| color/error | `--color-error` | `#F87171` |
| color/info | `--color-info` | `#7DD3FC` |

## Fonts (3)

| Token | CSS variable | Value |
|---|---|---|
| font/display | `--font-display` | Space Grotesk |
| font/ui | `--font-ui` | Inter |
| font/mono | `--font-mono` | JetBrains Mono |

## Spacing (6) — 4px grid

| Token | CSS variable | Value |
|---|---|---|
| space/s1 | `--space-s1` | 4px |
| space/s2 | `--space-s2` | 8px |
| space/s3 | `--space-s3` | 12px |
| space/s4 | `--space-s4` | 16px |
| space/s5 | `--space-s5` | 24px |
| space/s6 | `--space-s6` | 32px |

## Radius (4)

| Token | CSS variable | Value |
|---|---|---|
| radius/sm | `--radius-sm` | 4px |
| radius/md | `--radius-md` | 8px |
| radius/lg | `--radius-lg` | 12px |
| radius/xl | `--radius-xl` | 16px |

## Controls (3)

| Token | CSS variable | Value |
|---|---|---|
| control/heightSm | `--control-heightsm` | 28px |
| control/heightMd | `--control-heightmd` | 36px |
| control/heightLg | `--control-heightlg` | 44px |

List row height is 32px; panel padding 16px.

## Text styles (7)

| Style | Size / line height | Family | Weight |
|---|---|---|---|
| Display | 32 / 36 | Space Grotesk | 700 |
| Title | 22 / 28 | Space Grotesk | 700 |
| Heading | 16 / 22 | Inter | 600 |
| Body | 14 / 20 | Inter | 400 |
| Label | 12 / 16 | Inter | 500 |
| Caption | 11 / 14 | Inter | 400 |
| Code | 13 / 20 | JetBrains Mono | 400 |

## Enforcement

Raw hex values are allowed only in the theme module (generated constants). The CI hex audit
(Phase 1) fails any other source file that contains a raw color literal.
