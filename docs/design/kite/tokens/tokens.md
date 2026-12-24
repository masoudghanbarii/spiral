# Spiral design tokens

Exported from the Kite design system **Spiral** (`2d4b92d2-c3f8-4647-8317-12961a584067`),
collection `Spiral`, mode `dark` only. Kite exposes 44 variables; `design/tokens.json` adds
elevation, `control.minTouch` and three window-chrome colours read from the
title-bar frame (`chromeClose`, `chromeMinimize`, `chromeZoom`). 10 text styles.

`design/tokens.json` is the token source of truth (SPR-2586). This file mirrors it;
Kite's design system mirrors both. If they diverge, `design/tokens.json` wins and the Kite
system is corrected.

## Standing rules (from the Kite design system)

- **Colour restraint (owner decision, 22 Dec 2026):** neutrals first; ground, surfaces,
  borders and text carry ~95% of every view.
- **Gold means moving.** `#FFC21A` is the only saturated accent: one primary action,
  selection, focus or live element per view. Nothing decorative.
- **Semantic colours are muted and tiny.** success `#86A98F`, warning `#C9904F`,
  error `#C96F63`, info `#8B95A7`. They colour only a glyph or 6px dot — never a badge,
  chip or button background, border or label. Labels stay textSoft; surfaces stay neutral.
- **Danger/warning:** neutral surface, muted glyph or text only. No coloured outlines.
  Red fill only inside an actual destructive confirmation.
- **Toggle on-state uses gold600** `#CC8A00` so it never competes with the primary button.
- **Selected row = gold wash + gold left edge only**; no duplicate gold dot or signal.
- **Status never colour alone:** ○ queued neutral, ● building gold, ● verifying slate,
  ✓ merged/released sage, ⚡ parked amber, ⚡ failed rust.
- **Dark only.** Surfaces step up in lightness: `#09090B`, `#0F0F12`, `#16161A`, `#1E1E24`;
  1px hairline borders `#2A2A31`.
- **Type:** Space Grotesk titles, Inter UI, JetBrains Mono code/IDs/logs.
- **Density:** 4px grid, list rows 32px, controls 28/36/44, radius 4/8/12/16.
- **Component sheets/galleries:** labelled sections on a consistent grid, aligned baselines.
- Tier rule: Tier 1 frames are build spec; Tier 2/3 (billing, referrals, teams, cloud)
  are reference anatomy only.

## Color (24)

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
| color/success | `--color-success` | `#86A98F` |
| color/warning | `--color-warning` | `#C9904F` |
| color/error | `--color-error` | `#C96F63` |
| color/info | `--color-info` | `#8B95A7` |
| color/chromeClose | `--color-chromeclose` | `#F87171` |
| color/chromeMinimize | `--color-chromeminimize` | `#FFC21A` |
| color/chromeZoom | `--color-chromezoom` | `#4ADE80` |

## Fonts (3)

| Token | CSS variable | Value |
|---|---|---|
| font/display | `--font-display` | Space Grotesk |
| font/ui | `--font-ui` | Inter |
| font/mono | `--font-mono` | JetBrains Mono |

## Spacing (7) — 4px grid

| Token | CSS variable | Value |
|---|---|---|
| space/s1 | `--space-s1` | 4px |
| space/s2 | `--space-s2` | 8px |
| space/s3 | `--space-s3` | 12px |
| space/s4 | `--space-s4` | 16px |
| space/s5 | `--space-s5` | 24px |
| space/s6 | `--space-s6` | 32px |
| space/s7 | `--space-s7` | 48px |

## Radius (4)

| Token | CSS variable | Value |
|---|---|---|
| radius/sm | `--radius-sm` | 4px |
| radius/md | `--radius-md` | 8px |
| radius/lg | `--radius-lg` | 12px |
| radius/xl | `--radius-xl` | 16px |

## Controls (4)

| Token | CSS variable | Value |
|---|---|---|
| control/heightSm | `--control-heightsm` | 28px |
| control/heightMd | `--control-heightmd` | 36px |
| control/heightLg | `--control-heightlg` | 44px |
| control/minTouch | `--control-mintouch` | 44px |

List row height is 32px; panel padding 16px.

## Text styles (10)

| Style | Size / line height | Family | Weight |
|---|---|---|---|
| Display | 32 / 36 | Space Grotesk | 700 |
| Title | 22 / 28 | Space Grotesk | 700 |
| Heading | 16 / 22 | Inter | 600 |
| Body | 14 / 20 | Inter | 400 |
| Label | 12 / 16 | Inter | 500 |
| Caption | 11 / 14 | Inter | 500 |
| Code | 13 / 20 | JetBrains Mono | 400 |
| Micro | 10 / 14 | JetBrains Mono | 400 |
| Badge | 10 / 14 | Inter | 700 |
| Sidebar title | 15 / 20 | Space Grotesk | 700 |

## Alpha

| Token | Value |
|---|---|
| alpha/goldSelection | 0.14 |
| alpha/goldFocusRing | 0.25 |
| alpha/goldWash | 0.08 |

## Motion

| Token | Value |
|---|---|
| motion/fastMs | 90 |
| motion/baseMs | 160 |
| motion/slowMs | 280 |
| motion/easeOut | 0.2, 0.8, 0.2, 1 |
| motion/spinnerMs | 1600 |
| motion/revealMs | 1800 |
| motion/glowMs | 2400 |
| motion/helixLoopMs | 9000 |

## Elevation

| Token | Value |
|---|---|
| elevation/raised | one surface step up plus a 1px border |
| elevation/floating | offsetY 12, blur 32, #000000 at 0.6 |
| elevation/focus | border gold400, ring width 3, ring alpha 0.25 |

## Enforcement

Raw hex values are allowed only in the theme module (generated constants). The CI hex audit
(Phase 1) fails any other source file that contains a raw color literal.
