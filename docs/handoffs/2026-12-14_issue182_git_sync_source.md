# Issue #182 — durable Git sync source storage with reconciliation of open PR rows

Issue: https://github.com/masoudghanbarii/spiral/issues/182 · handoff 2026-12-14 ·
Status: SHIPPED as PR #527 — the merge is `fced6ae`, released as `v2026.12.59`
(the `deployed` marker rides it); the same slice carries the implementation
(`spiral-store/src/sync.rs`, `spiral-core/src/sync.rs`,
`spiral-exec/src/sync_reconcile.rs`, the `spiral sync` command, the intake and
reactor wiring), the ten regression tests of the handoff (a–j) and the
runtime soak evidence (a wedged row converged against the real host, the
scorecard and the JSON API reconciling).

One build-shape amendment (recorded so the doc reads like what shipped): the
durable inbox's rows live **inside** the binding's versioned source record
(one document per binding — every mutation one atomic commit, the transaction
discipline the issue asks for with no cross-file dance), not as a separate
`inbox/` JSONL; the locks are `sync/locks/{binding, source/<owner>__<repo>.lock,
reconcile}`.

## Verified current state (code evidence)

- **No durable sync source record exists.** The trace store's per-source
  positions are byte cursors only (`spiral-store/src/ingest.rs`,
  `cursors/daemon.json`) for the daemon log; nothing holds a versioned record
  per Git binding (credential ref by key id, generation counter, event-log
  position). A `hooks/` ledger exists for push-hook provisioning (issue #108)
  and carries only `last_delivery_s` — no cursor, no generation, no claims.
- **Webhook events are not durable before processing.** The intake
  (`spiral-cli/src/intake.rs`, `judge_frame`) judges every SSE frame straight
  from the wire; judged runs go to an in-memory queue
  (`spiral_core::intake::IntakeState`, `builder_runner::JobQueue`). A webhook
  that arrives while the intake is down is lost forever (smee relays are not
  replayable): a PR closed or merged on the host during downtime leaves a
  wedge the fold never moves (`state.rs` advances only from received spans).
- **A poll backstop exists but is unbounded against failure modes.**
  `spiral-exec/src/ingest_github.rs` re-reads GitHub facts per reactor pass
  for items in `Building`/`Verifying`/`ReviewPending` (or Merged-unreleased)
  within a flat 30-day window (`RECENT_WINDOW_SECS`), with no page cap per
  pass, no backoff, no error classification (a deleted repo/PR is just an
  `errors` counter), and no coordination lock against a second replica
  working the same rows.
- **The house pattern for a store artifact is proven.**
  `spiral-store/src/trigger_state.rs` (issue #131): `triggers/` with
  `schema.json` + JSONL tables + per-item pointers written atomically
  (temp + rename), `migrate_up`/`migrate_down` that leave nothing behind, and
  an event pass called from `spiral ingest`. `spiral-store/src/automation_store.rs`
  (issue #101) contributes the mkdir row-lock pattern (atomic `mkdir`, mtime
  lease, `Busy` on refusal — no marker file, never a stale-marker race).
  `spiral-core/src/hooks.rs` (issue #108) contributes the claim model with a
  two-minute timeout and lazily reset stale claims.
- **Scorecards and the JSON API fold from spans** (`spiral-core/src/scorecard.rs`,
  `spiral-cli/src/serve.rs`), so a reconciliation that appends the host's true
  facts as ordinary `pr_merged`/`issue_closed` spans converges every view
  without new read paths (ADR-0001 D5: state is a fold over spans).

## Shipped design

1. **The `sync/` store artifact** (`spiral-store/src/sync.rs`), home-relative
   like every artifact (ADR-0001 D4/D12, directories `0700`, files `0600`):
   - `sync/schema.json` — the artifact's schema declaration, incl. the
     machine-readable `"lock_order": "binding-then-source"` annotation.
   - `sync/bindings.jsonl` — one `SyncBinding` per line: the Git binding
     definition (`owner/name`), its credential reference **by key id, never
     materialized**, and the service-actor registry (the managed apps /
     automation identities / bots this binding knows).
   - `sync/sources/<owner>__<repo>.json` — the **versioned sync source
     record** per binding: `schema`, `generation` counter, `cursor` (the
     event-log position: the last inbox sequence consumed), the active
     `claim`. Every mutation is one atomic rewrite (temp + rename), so an
     aborted write leaves attempt state exactly as before — no half-written
     attempt rows or advanced cursors.
   - `sync/inbox/<owner>__<repo>.jsonl` — the **durable inbox**: one row per
     received push/PR event (`seq` = queue position, delivery id, kind, head
     sha, `attempt` anchor when claimed). A burst enqueues as **one write
     transaction per flush** (a single atomic whole-file commit); a
     consumption flush removes the delivered rows in one atomic rewrite.
   - `sync/reconcile/<owner>__<repo>.json` — the reconciliation state:
     position, backoff seconds, last-pass stamp, caps.
   - `sync/locks/{binding,source/<repo>,reconcile}` — the mkdir locks.
   - `migrate_up` / `migrate_down` as the triggers precedent: down removes
     `sync/` whole, nothing references into it, `spiral ingest`/`run` keep
     their behaviour after a rollback.
2. **Durable enqueue before processing** (the intake wiring):
   `judge_frame` first enqueues the frame's events through the sync store's
   **one batched flush**, then judges **from the flushed durable rows**, then
   removes them with one consumption flush. A kill mid-frame loses nothing:
   the next start finds the rows in the inbox. First receipt of a repo
   auto-provisions the binding + source record (D1: observe first).
3. **Push coalescing** (pure, `spiral-core/src/sync.rs`): among queued push
   events of one binding, keep the latest head only; an event already claimed
   by a started sync attempt keeps its queue position and its active claim,
   and its head is never overwritten. Coalescing runs at the consumption
   boundary, keyed by binding.
4. **Claim/generation fencing**: the sync attempt's claim carries its
   generation; `complete_attempt` revalidates (holder, not expired,
   generation unchanged) and refuses otherwise (`StaleClaim`) — a claim whose
   expiry passed or whose generation was taken over by a newer one can never
   write its results (the house `updated_at` guard of hook cleanup, issue
   #108 step 5, generalized and made generation-aware).
5. **Lock ordering, enforced**: every store path that takes both locks takes
   the **binding-level lock first, then the source lock** — through one
   shared `acquire` helper, with the pure `check_lock_order` assertion and
   the `binding-then-source` annotation persisted in `schema.json` and the
   binding table. The ordering is asserted by a regression test so a future
   source-first path cannot compile-shy in.
6. **Service-actor registry** (pure, in the binding): `eligible` filters the
   registry out of member lists, `member_count` counts eligible members only,
   `resolve_credential`/token resolution refuse an actor identity
   (`ServiceActor`). The binding's own credential ref always names an
   eligible member, never an actor.
7. **The reconciliation pass** (`spiral-exec/src/reconcile.rs` + CLI
   `spiral sync reconcile`), the bounded schedule being the reactor loop: due
   when the state's gap passed (default 900 s; `--force` for a manual pass):
   - **Idempotent**: skips rows already terminal in the fold (`Merged`,
     `Released`, `Live`, `Closed`, failed sides) — nothing closed twice.
   - **Bounded**: at most `page` rows per binding (default 10) and `cap`
     rows per pass (default 25); the position cursor pages the remainder
     across passes.
   - **Rate-limit aware**: a rate-limit answer ends the pass and doubles the
     backoff (capped at 3600 s); a pass never hammers.
   - **Error classification**: a deleted repository or removed PR surfaces
     as a `sync_error` span (`repo_deleted` / `pr_deleted` / `transport`),
     never as a silent closure; the row stays open for the operator.
   - **Serialized across replicas**: the pass holds `sync/locks/reconcile`
     (the mkdir lock with the lease); a second replica gets `Busy` and
     retries after the lease, double-processing impossible.
   - The host's truth lands as the ordinary GitHub facts (`pr_merged` with
     `attrs.pr`/`attrs.sha`, `issue_closed`), so **the fold, run scorecards
     and the JSON API converge from spans** — no new read surfaces.
8. **Spans**: `sync_enqueued` (one per batched flush, fleet-level: rows, seq
   range — never per event), `sync_attempt_started`/`_completed`/`_aborted`
   (the attempt ledger, `aborted` = the stale-claim refusal named), and
   `sync_reconciled` (the pass counters). All fleet-level except the
   convergence facts, which carry the item.

## Tests (one per pitfall, issue handoff steps 7a–7j)

- (a) an expired claim cannot complete a write (`StaleClaim`, nothing written).
- (b) a both-locks path with the order reversed is caught by the assertion.
- (c) a burst of 25 pushes enqueues in one flush (one inode commit, seq-contiguous).
- (d) a service actor is absent from the eligible members, the count and the
      credential/token resolution (refused, not phantom).
- (e) a forced rollback mid-attempt (a failed write) leaves cursor, generation
      and inbox exactly as before.
- (f) coalescing keeps the started attempt's queue position and its claim and
      the oldest position, collapsing to the latest head.
- (g) reconciliation skips a row already Merged (no second fact).
- (h) page + cap bound one pass (a full-repo sweep is split across passes).
- (i) a deleted repo surfaces as `sync_error` (`repo_deleted`), never closed.
- (j) a second replica holds the coordination lock; the first gets `Busy`.
- Plus: migration down leaves no residue; the intake enqueues before judging
  (a mid-judge kill replays the row); the reconcile facts fold to the item's
  true state and the scorecard totals match the JSON API's counts.

## Soak (final verification)

Scratch `SPIRAL_HOME` + scratch factory dir; drive the real CLI: enqueue a
burst, kill the process mid-attempt, restart, reconcile against the real Git
host (`gh`), then assert convergence — the wedged row's fold state flips to
the PR's true state and `spiral score`'s totals equal `/api/scorecards`
(the JSON API) for the same store.
