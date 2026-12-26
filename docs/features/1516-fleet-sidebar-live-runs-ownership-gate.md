---
issue: 1516
pr: 3929
area: ui
status: shipped
date: 2026-12-25
---
# The Fleet sidebar's live runs, with the open action's fallback chain

The sidebar now has a **Live runs** section that only ever paints a
confirmed pairing: while the viewing session's daemon read is pending it
renders nothing ("no exclusions yet" is no render trigger), and once the
read has answered it paints one row per run the pairing confirms — fold
state, run health (the one liveness derivation), elapsed time and agent.
A fold-only Building item no pairing confirms never shows: activity
another reader owns stays unasserted.

Clicking a row opens the run through the fallback chain: a pane this
window owns resumes (never a duplicate route), another live window's pane
routes there (`Effect::RouteLivePane`, the focus handoff), and a stale
reference — closed, or its window gone — falls back to the run record: no
panic, not a no-op, never a dropped destination. The pane registry lives
in the fold (`AppState::live_panes`). `spiral serve`'s JSON API is
untouched; the desktop view is additive.
