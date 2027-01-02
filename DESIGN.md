# Spiral design system - DESIGN.md

This file and [`design/tokens.json`](design/tokens.json) are the single source
of truth for Spiral's look (ADR-0001 D15, egui). Every design-system change
reads from the token file; `scripts/validate_design_tokens.py` (part of
`scripts/ci.sh`) keeps the file and this document in step. The look: dark,
fast, "gold means moving" - surfaces step up in lightness, never in hue, and
gold is the only chroma, so wherever it appears, something is happening or
needs attention.

## Rules

**One gold primary per view.** Gold marks the primary action, focus, selection,
progress and the live cursor - nothing decorative.

**Focus is always visible.** Every focusable control shows a gold border
(`elevation.focus.border` = `gold400`) plus a 3px ring at 25% alpha.

**Window chrome is not status.** The three title-bar dots are macOS window
controls taken from the frame; they are the only place `chromeClose`,
`chromeMinimize` and `chromeZoom` appear and they never indicate work state.

**Status color is never alone.** `success`, `warning`, `error`, `info` always
appear with a glyph or label (from `glyph()` in `spiral-core::app`); color is
never the sole signal.

**Type.** Space Grotesk for display and titles, Inter for the interface,
JetBrains Mono for code, ids and logs. Static TTF files are bundled; no network
fetch (see the theme issue). **Density.** Controls are 28–36px high; 44px for
primary buttons and touch targets, so nothing small and precious.

**Voice.** Short, verbs first: "Run build". Errors say what happened and what
to do next. No exclamation marks, no emoji. **Motion.** Nothing bounces;
durations and easing come from the tokens. Loading uses the spiral mark itself
(see the motion issue); reduced motion shows the static mark - nothing loops.
**Contrast.** Body text at least 4.5:1 against its surface. Gold400 on ground
is about 12:1; text on gold uses `onGold`.

### Work-item state to color mapping

Every `ItemState` variant (`spiral-core::state`) and its color:

| State      | Glyph | Color     |
| ---------- | ----- | --------- |
| Seen       | ○     | textSoft  |
| Queued     | ○     | textSoft  |
| Building   | ●     | gold400   |
| Verifying  | ●     | info      |
| ReviewPending | ○ | info      |
| Merged     | ✓     | success   |
| Released   | ✓     | success   |
| Live       | ✓     | success   |
| Closed     | ✓     | textMuted |
| Answered   | ✓     | textMuted |
| Parked     | ⚡     | warning   |
| Failed     | ⚡     | error     |
| RolledBack | ⚡     | error     |
| Cancelled  | ⚡     | warning   |
| Interrupted | ⚡    | warning   |
| Partial    | ○     | info      |
| Stopped    | ⚡    | warning   |
| Resuming   | ○     | info      |
| Continued  | ○     | info      |

## Token reference - every token in `design/tokens.json` with its use

### color

| Token | Value | Use |
| --- | --- | --- |
| ground | `#09090B` | App background, darkest surface |
| surface1 | `#0F0F12` | First surface step: panels, cards |
| surface2 | `#16161A` | Second surface step: raised rows, popovers |
| surface3 | `#1E1E24` | Third surface step: overlays, dialogs |
| border | `#2A2A31` | Default hairline between surfaces |
| borderStrong | `#34343C` | Emphasised borders and separators |
| text | `#F4F1EA` | Primary text on any surface |
| textSoft | `#A8A59C` | Secondary text, waiting-state items |
| textMuted | `#8A877E` | Muted text, closed/answered items |
| gold100 | `#FFE08A` | Subtle gold highlights on dark |
| gold300 | `#FFD34D` | Hover states on gold accents |
| gold400 | `#FFC21A` | The gold: focus ring, Building, primary accents |
| gold500 | `#F5A800` | Gold fills, pressed gold buttons |
| gold600 | `#CC8A00` | Borders on gold, secondary gold accents |
| gold700 | `#8F5F00` | Quiet gold outlines, large fills |
| gold900 | `#3A2800` | Washes and shadows behind gold |
| onGold | `#1A1200` | Text on top of any gold fill |
| success | `#86A98F` | Positive, running-late states (with glyph) |
| warning | `#C9904F` | Parked attention (with glyph) |
| error | `#C96F63` | Failure and rollback (with glyph) |
| info | `#8B95A7` | Verifying and review-pending states (with glyph) |
| chromeClose | `#F87171` | macOS window control, close (chrome only) |
| chromeMinimize | `#FFC21A` | macOS window control, minimize (chrome only) |
| chromeZoom | `#4ADE80` | macOS window control, zoom (chrome only) |

### alpha

| Token | Value | Use |
| --- | --- | --- |
| goldSelection | 0.14 | Selected row and node gold tint |
| goldFocusRing | 0.25 | Alpha of the 3px focus ring |
| goldWash | 0.08 | Hover and progress gold washes |
| disabled | 0.5 | Opacity of a control that cannot act yet |

### font

| Token | Value | Use |
| --- | --- | --- |
| display | "Space Grotesk" | Display and title text |
| ui | "Inter" | Interface text |
| mono | "JetBrains Mono" | Code, ids and logs |

### type

| Token | Size/line | Weight | Family | Use |
| --- | --- | --- | --- | --- |
| display | 32/36 | 700 | display | One big title per view |
| title | 22/28 | 700 | display | Section and panel titles |
| heading | 16/22 | 600 | ui | Headers inside panels |
| body | 14/20 | 400 | ui | Default reading text |
| label | 12/16 | 500 | ui | Labels, badges, toggles |
| code | 13/20 | 400 | mono | Code spans, ids, logs |
| caption | 11/14 | 500 | ui | Captions, timestamps |
| micro | 10/14 | 400 | mono | Shortcuts |
| badge | 10/14 | 700 | ui | Count badges |
| sidebarTitle | 15/20 | 700 | display | Fleet and sidebar titles |

### space, radius and control

| Token | Value | Use |
| --- | --- | --- |
| space s1 | 4 | Icon-to-label gaps |
| space s2 | 8 | Inside controls and list rows |
| space s3 | 12 | Between related controls |
| space s4 | 16 | Inside panels, default padding |
| space s5 | 24 | Between panels and groups |
| space s6 | 32 | Page gutters, section spacing |
| space s7 | 48 | Largest separation between regions |
| radius sm | 4 | Tags, badges, inputs |
| radius md | 8 | Buttons, knobs, list rows |
| radius lg | 12 | Panels, cards, menus |
| radius xl | 16 | Dialogs, floating overlays |
| control heightSm | 28 | Compact rows, small toggles |
| control heightMd | 36 | Default buttons, inputs, selects |
| control heightLg | 44 | Primary buttons |
| control minTouch | 44 | Minimum touch target, anywhere |

### elevation

| Token | Value | Use |
| --- | --- | --- |
| raised | one surface step up plus a 1px border | Raised rows, hover panels |
| floating | offsetY 12, blur 32, `#000000` at 0.6 | Popovers, dialogs |
| focus | border gold400, ringWidth 3, ringAlpha 0.25 | Keyboard focus everywhere |

### motion

| Token | Value | Use |
| --- | --- | --- |
| fastMs | 90 | Hovers, presses, toggles |
| baseMs | 160 | General UI transitions |
| slowMs | 280 | Panel reveals, view changes |
| easeOut | [0.2, 0.8, 0.2, 1] | The one curve; no bounce anywhere |
| spinnerMs | 1600 | Small spiral spin loop |
| revealMs | 1800 | Spiral mark reveal animation |
| glowMs | 2400 | Slow glow pulse on live elements |
| helixLoopMs | 9000 | Helix animation loop |
