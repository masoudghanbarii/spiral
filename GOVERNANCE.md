# GOVERNANCE — the factory's hard rules

The agent runs this factory work under principles and hard invariants. The
principles say what good looks like; the invariants are the testable rules the
code enforces — a change that violates one never merges, or a run that
violates one never passes. Each invariant names its enforcement site so the
rule and the code cannot drift apart silently.

## The pillars, ranked

1. **Correctness over speed.** Nothing merges unless green, and a run is
   accepted only on measured evidence. A fast wrong answer loses.
2. **Coverage is never spent.** Tests and assertions that exist are the
   factory's savings; an accepted change never deletes them to look cleaner.
3. **Substance over churn.** A run's diff is accepted on what it *says*
   (measured shape), not on what it claims. Cosmetic sweeps, speculative
   declarations and coverage reshuffles fail the gate — and an item that
   keeps producing them parks itself.
4. **Bounded blast radius.** A run carries a bounded slice — a ceiling on
   files and lines — and the factory's own plumbing is frozen.
5. **Evidence over judgment.** Every acceptance, rejection and park is a
   span in the store, with a stable reason the fold, the scorecards and the
   analysis engine read. Rules are code, measured, not vibes.

## The hard invariants

- **G1 — The factory's plumbing is frozen.** The paths
  `factory/factory.toml `[frozen]`` and every glob in
  `factory/invariants.toml` (read them; this document does not duplicate
  them) change only through the factory-improvement protocol below. Agent
  runs may not touch them.
- **G2 — Green-only merge.** A pull request merges only through
  `scripts/release_gate.sh`'s verification (the release gate is the single
  arbiter: build, tests, checks). A red or unknown state never merges.
- **G3 — No speculative scaffolding.** A purely additive diff whose substance
  is only type declarations — at least `SPECULATIVE_MIN_TYPES` of them, short
  (`SPECULATIVE_MAX_LINES_PER_TYPE`) — is churn: types declared before
  anything exercises them. Enforced by the anti-churn gate
  (`spiral_core::governance`, class `Speculative`).
- **G4 — No cosmetic sweeps.** A trivial diff spread thin — at least
  `COSMETIC_MIN_FILES` touched by at most `COSMETIC_MAX_LINES` lines together
  — is churn with no behavior change. Enforced by the gate (class
  `Cosmetic`).
- **G5 — The megadiff ceiling.** A diff above `MAX_FILES` files or
  `MAX_LINES_CHANGED` changed lines exceeds the slice a run may carry —
  the hard ceiling no run passes. Enforced by the gate (class `MegaDiff`)
  and relied on by the measurement, which skips the bounded patch scan for
  diffs past the ceiling.
- **G6 — The churn stop rule parks.** An item whose last `park_after`
  consecutive runs were all gate-rejected is parked — a churn loop never
  runs forever. Enforced by the runner loop
  (`spiral_core::governance::stop_rule`, `DEFAULT_PARK_AFTER_RUNS`).
- **G7 — The quality ratchet only tightens, and raises are logged.** The
  committed budgets in `factory/factory.toml` (`[quality_budget]`) must not
  move except when the measured counts grew — and every raise carries a
  comment naming the issue and the reason, plus a `since` timestamp. The
  check fails at merge time otherwise.
- **G8 — Fail open on unmeasurable, fail closed on unverified.** A worktree
  the runner cannot measure (`None`) produces no verdict and never fails a
  run — a missing reading is not an accusation. But a run whose gate never
  ran is unverified: it is not accepted on faith either. The gate only
  rejects what it can label; the runner only accepts what a measured gate
  let through.

## The anti-churn ladder (first match wins)

The gate's input is one `DiffSummary` — five measured counts, the data —
and its output is one verdict. The ladder's precedence is itself invariant:
coverage-padding outranks the other churn labels, and the ceiling outranks
everything.

1. **MegaDiff** — above the G5 ceiling, rejected.
2. **CoveragePadding** — a diff that deletes test assertions or test
   scaffolding (`removed_asserts ≥ 1`), rejected: **an accepted run never
   deletes assertions** — pillar 2 as a measured rule.
3. **Speculative** — G3's declarations, rejected.
4. **Cosmetic** — G4's sweep, rejected.
5. **Substantive** — everything else; the only accepted class. The gate
   never speculates forward: a diff below every rule passes.

Classes and constants live in `rust/crates/spiral-core/src/governance.rs`
(`ChurnClass`, `MAX_FILES`, `MAX_LINES_CHANGED`, `COSMETIC_MIN_FILES`,
`COSMETIC_MAX_LINES`, `SPECULATIVE_MIN_TYPES`,
`SPECULATIVE_MAX_LINES_PER_TYPE`) — numbers of record, each with its own
tested edges. The rejection spans, the park span and the failure signatures
(`anti-churn`, `anti-churn-parked`) are what the fold and the scorecards
read; the classes ride spans in `rust/crates/spiral-exec/src/runner.rs`.

## The stop rule, as testable rules

1. Every started run yields a verdict — the gate's class when it rejected,
   `Substantive` when the fleet recorded a successful finish, otherwise no
   verdict.
2. An item parks exactly when its last `park_after` verdicts are all
   rejected classes.

3. No verdict (never started, pre-gate failure, all models failed) breaks
   the streak: `park_after` counts verdicts, not runs.
4. A park is one span, one comment, once — and the fold takes the item to
   `Parked`; dequeuing wakes it and the count starts over.
5. The history reads the item's own trail keyed by run number
   (windowed at `run_started`); an unreadable trail counts nothing.

`park_after` defaults to `DEFAULT_PARK_AFTER_RUNS` (2) in the module; the
tests in `rust/crates/spiral-exec/tests/runner_loop_tests.rs` exercise each
rule above.

## The improvement-PR intake

A change that must touch the frozen plumbing of G1 travels as an
improvement PR, and only as this protocol says:

1. **Named intent.** The PR states which invariant it strengthens or relaxes,
   the reason, and the evidence (a measured count, a failing case, a ceiling
   bite).
2. **One protocol per class of change.** Relaxing a G1 frozen path, raising a
   G7 budget, or moving a gate constant are different intake lanes; a PR
   names its lane and does not mix lanes.
3. **The ratchet moves in one direction.** A G7 raise happens only when the
   measurement justifies it, with the logged comment and `since` the budget
   format requires; the check enforces the shape at merge time.
4. **Gate stays judge.** An improvement PR's own runs pass the same
   invariants as everything else; its PR body says how the ladder treated
   its diff (measured classes, any rejections and why).
5. **Recorded.** A merged improvement PR lands with a handoff note and, when
   user-visible, a feature record — like every other slice.

**In force — the code:** the protocol's verification lands as data and a
verdict in `rust/crates/spiral-core/src/governance.rs`. A PR body carries a
`<!-- governance-proposal -->` block — `lane:`, `invariants:`, `pillar:`,
`evidence:`, `self-assessment:`, `gate-report:` — and
[`parse_proposal`] reads it,
[`intake_verdict`] judges it fail-closed (one lane; the lane's own invariant
named — `frozen-path` → G1, `budget-raise` → G7, `gate-constant` → one of
G3/G4/G5; a ranked pillar; no empty words), and a rejection rides a
`governance_intake` span the state fold turns into a failed item (the
anti-churn precedent). The pillars are ranked constants — [`PILLARS`] and
[`select_pillar`]: the improve loop picks the highest-ranked pillar with
open work, taste is not a pillar. The `[governance_intake]` factory table
arms it (`off` the default; `shadow` decides and records; `on` rejects at
intake). Lane 3 — the ratchet's shape — stays enforced by the merge-time
check exactly as before.
