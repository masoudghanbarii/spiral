# Issue #179 — batch query layer for the fleet listing endpoints (eliminate N+1)

Issue: https://github.com/masoudghanbarii/spiral/issues/179 · handoff 2026-12-14 ·
Status: SHIPPED as PR #518 — investigation below; the same slice carries the
implementation (`spiral_store::trace_batch`, `state::fold_batch`, the rewired
listings), the N+1 regression tests and the benchmark evidence.

## Verified pattern (code evidence)

The trace store is one append-only JSONL file per work item
(`traces/<owner>__<repo>/<issue>.jsonl`, `spiral-store/src/trace.rs`). Every
fleet listing endpoint reads it with the same shape: `store.list_items()` (one
directory walk) followed by **one `store.read_item(&item)` call per item** —
an N+1 query pattern at the store-API level (N+1 store queries + N separate
file open/read sequences per listing request). The audited call sites, each
with its identifier type (`ItemRef` = owner/repo#issue):

1. `workitems_payload` — `spiral-cli/src/serve.rs` (~1129-1132): the queue
   snapshot `GET /api/workitems` (ADR-0001 F4). The primary hot path; the
   desktop app polls it.
2. `scorecards_payload` — `serve.rs` (~1267-1276): `GET /api/scorecards`
   (ADR-0001 F7).
3. `collect_payload` delivery-quality section — `serve.rs` (~681-687):
   `GET /api/lifecycle` (issue #93 rows).
4. `reviews_payload` — `serve.rs` (~2440-2448): `GET /api/reviews` (issue
   #129).
5. `collect_sessions` — `serve.rs` (~2771-2778): `GET /api/sessions` (issue
   #149).
6. `locate_session` — `serve.rs` (~3173-3175): a lookup (short-circuits on
   the first match), not a listing — out of the batch scope.
7. `scan_rows` — `spiral-store/src/stage_history.rs` (~55-72): the run
   listing `GET /api/stage_history` (issue #103) reads every item + every
   fleet day one call at a time.
8. `experiments_payload` — `spiral-cli/src/experiment.rs` (~67-72): `spiral
   experiment list` and `GET /api/experiments` (issue #38).
9. `metrics.rs` (~131-135 delivery sweep, ~155-166 `collect_scorecards`):
   `spiral metrics` / `GET /api/metrics` (issues #36/#93).
10. `score.rs` (~89-99): the `spiral score` fleet listing.
11. `run.rs` (~362-368 `action_history`, ~406-415 and ~494-503 the
    `spans_by_item` builders): the reactor pass and the defect linker read
    the whole fleet one item at a time.
12. `release_check.rs` (~106-108): the release decision read (issue #33).
13. `intake.rs` (~1518-1521): the intake queue gate's store scan.

**The assignment map needs no rework**: the lifecycle
`assignment_map` (`spiral-core/src/lifecycle.rs:1656`) is already a bulk,
pure fold over the ledger's run rows — one pass, no per-item store queries
(the issue's "assignment map" surfaces are ledger-driven, not
trace-store-driven). Verified; listed here so the ship records it.

## Shipped design

1. **Batch query layer** — `spiral_store::trace_batch` (a new module next to
   `trace.rs`, store owns the I/O per ADR-0001 D2):
   - `TraceStore::read_all_items(&self) -> BatchTraces` — the all-items bulk
     fetch every listing endpoint needs: **one** directory pass over
     `traces/<owner>__<repo>/`, **one** file read per trace file, spans
     grouped into a `BTreeMap<ItemRef, ItemTrace>` (the store's reader order
     preserved: spans sorted by `ts` then `id`; keys sorted owner, repo,
     issue). One store query replaces the `list_items` walk + N `read_item`
     calls; per-file `read_file` semantics (tolerant counts, empty-on-absent)
     are reused verbatim so parse-error and tolerance parity is structural.
   - `TraceStore::read_items(&self, items: &[ItemRef]) -> BatchTraces` — the
     explicit-identifier bulk fetch: input **deduplicated** (first occurrence
     wins), **chunked** at a configurable boundary (`trace_batch::DEFAULT_CHUNK
     = 200`, the safe bound under the parameter/limits the issue names — the
     JSONL equivalent is bounded opens per fetch), each chunk reading only the
     requested repos' directories once. Absent items return empty traces,
     exactly like `read_item` (never-fail reads).
   - `BatchStats { store_ops, files_read }` rides `BatchTraces`:
     `store_ops` counts **store read operations issued** (the N+1 regression
     seam — one bulk fetch counts 1, while the old pattern counts 1 + N);
     `files_read` counts the trace files opened. This is what the regression
     tests assert.
   - **Empty input** returns an empty collection with **zero** store
     operations — no directory walk, no file read.
2. **Batch fold** — `spiral-core/src/state.rs` (pure, ADR-0001 D2):
   `state::fold_batch(pairs) -> BTreeMap<ItemRef, ItemView>` folds
   `(ItemRef, spans)` pairs in one pass and applies the store-file-
   authoritative item-ref fill (`view.item = Some(item)` when the fold left
   it unset) uniformly — the rule every listing loop currently inlines. Per-
   item parity with `state::fold` is pinned by test.
3. **Rewired hot paths** — endpoints 1-8 and 10-13 take spans/views from the
   bulk fetch; the `workitems_payload` row build (view + `latest_run_status`
   + last-finished outcome + retry/manual-run folds) runs per item off the
   already-batched spans, unchanged in shape and byte-identical in output.
   The queue snapshot payload additionally carries a top-level additive
   diagnostics key `"trace_reads": N` (store operations the build issued) —
   the observable the N+1 regression test asserts and the desktop can use as
   a freshness/latency signal. No other payload keys change.
4. **Parity and edge cases pinned by tests**
   (`spiral-store/tests/trace_batch_tests.rs`, `spiral-core` fold-batch tests,
   `spiral-cli/tests/server_contract.rs`):
   - N+1 regression: a 100-item store; `GET /api/workitems` asserts
     `trace_reads <= 4` (deterministic constant — 1 bulk fetch; the
     per-item pattern would read 101) regardless of item count, and the
     store-level test asserts `read_all_items().stats.store_ops == 1`.
   - Chunking: 600 items through `read_items` (chunk 200) — **3** store
     operations, all 600 traces returned, nothing dropped, order stable.
   - Parity: duplicates, a single identifier, mixed present/absent — the
     batch map per identifier equals `read_item`'s result; `fold_batch`
     equals per-item `fold`; the endpoint payload equals the per-item
     reference computation on a mixed store (including malformed lines).
   - Empty input: empty slice → empty map, `store_ops == 0`; empty store →
     empty items, no panics.
5. **Benchmark (operational evidence, not a CI gate)**: a 100-item store
   (20 spans per item), both paths warmed, shipped implementation
   measured: the per-item pattern **12.9ms** vs the bulk fetch
   **2.8ms — 4.5x** (the target was ≥3x; the parallel fetcher is the
   lever, the serial bulk read alone measured ~1x). The query count
   invariant (`read_all_items().stats.store_ops == 1` and the endpoint's
   `trace_reads <= 4`) is the deterministic CI-asserted seam.

## Tests

- trace_batch_tests: the 100-item bulk fetch (1 store op, all items), the
  600-item chunked fetch (3 ops, complete set, stable order), parity
  (`read_items` vs `read_item`, duplicates/absent/single), empty-input
  zero-query, and parse-error tolerance riding along.
- state tests: `fold_batch` per-item parity, the item-ref fill rule, empty
  input.
- server_contract: the 100-item store's `/api/workitems` body —
  `trace_reads <= 4`, rows identical to the per-item reference, tolerance
  and ordering intact; the additive key alone is new.
- The existing suites run unchanged (payload shape otherwise untouched).
