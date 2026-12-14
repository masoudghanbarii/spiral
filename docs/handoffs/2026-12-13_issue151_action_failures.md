# Issue #151 — surface per-action failures within run log streams

Issue: https://github.com/masoudghanbarii/spiral/issues/151 · handoff 2026-12-13 · evidence below.

## Verified defect (code evidence)

- The state fold (`spiral-core/src/state.rs`, the ADR-0001 F4 table) has no
  per-action span kind: `run_finished`'s `attrs.status == "success"` alone
  flips an item to `Answered` (line ~226), so a run whose embedded actions
  (file edits, tool calls) failed folds to a green item — the exact
  "green run with failures" mask the issue reports.
- The daemon-log conversion (`spiral-core/src/ingest_daemon.rs`) routes
  `kind → kind` 1:1 with every non-routed field preserved in `attrs`, so a
  per-action record once it exists needs **no new ingest machinery** — only
  a fold rule and a view surface.
- The item view (`ItemView`) already carries the precedent counters
  (`retries`) this feature's counters mirror.

## Shipped design

1. **Span kind** `action_failed` (item-routed like run_started; the runner/
   daemon emit it when a discrete action — `file_edit`, `command`,
   `tool_call` — fails or ends ambiguously):
   - `attrs.action`: the action family; `attrs.target`: what was acted on.
   - `attrs.status`: **`failed`** or **`ambiguous`** — present and
     authoritative always, never inferred from an exit code (the issue's
     row 2).
   - `attrs.reason`: the error detail when one exists; absent otherwise.
   - Emission point: any producer writing JSONL into the daemon log
     (the ingest conversion already routes it); the span constructor
     (`runner::action_failed_span`) keeps the contract in one place.
2. **Fold rule** (state.rs, mirroring the empty-run gate's precedent):
   - `status == "failed"` → an item in `Building` flips to `Failed`; the
     view's `action_failures` counter increments (every span counts — the
     surfaced record is never dropped).
   - `status == "ambiguous"` → the `action_ambiguous` counter increments;
     the state stays unchanged (ambiguous is surfaced for review, never
     silently a success and never a hard failure).
   - The completion mask (the issue's row 4): a `run_finished` with
     `status == "success"` and no PR may only fold an item to `Answered`
     when **no action failed in that run** — the in-run flag resets on
     every `run_started`, so a genuinely retried round re-arms correctly
     while a green-finished run with a failed edit inside it stays `Failed`.
   - Non-`Building` items (verifying/merged) only count — the append-only
     model never rewrites reached states; the counters surface for the
     verifier and the scorecard.
3. **View + surface**: `ItemView.action_failures` / `.action_ambiguous`
   (serde like `retries`), and the lifecycle dashboard's work-items table
   gains the "action failures" cell next to the retries one (page.rs) —
   with the ambiguous count in the cell's tooltip.
4. **Scope note**: the kernel-auditd/VM rows belong to #145; this issue is
   the span-contract + fold surface. The emission integration (per-action
   parsing out of the opencode stream archive) is the natural follow-up —
   the ingest contract here accepts the records the moment that lands.

## Tests

- state_tests: `Building + action_failed(failed) → Failed`; `Answered`
  blocked by an in-run action failure; `ambiguous` counts and never flips;
  the Merged-after-failure chronology (the counters ride, the state stays —
  append-only); the counter totals ride across a retry round.
- ingest_daemon: a daemon record `{kind: action_failed, ...}` converts
  1:1 with attrs intact.
- page.rs: the work-items header gains the new column (contract pinned by
  the existing string-surface pattern).
