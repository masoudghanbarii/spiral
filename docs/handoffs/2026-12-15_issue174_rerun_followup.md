# Issue #174 — a follow-up steering message on the rerun (retry) flow, reaching the next attempt's prompt

Issue: https://github.com/masoudghanbarii/spiral/issues/174 · handoff 2026-12-15 ·
evidence below. Slice: the follow-up rides the existing rerun machinery end to end —
the JSON retry endpoint's body param → the `retry_initiated` span attrs → the runner's
store-requeue reconcile → the `queued`/`run_started` span attrs → the builder prompt
builder — with no new HTTP route and no new work item, mirroring the shipped
force-start pattern of issue #141.

## Verified current state (code evidence)

- **The rerun flow is the retry flow.** `POST /api/runs/{item}/retry` (and the
  `/api/v1/runs/{item}/retry` alias) is `api_retry` in `spiral-cli/src/serve.rs`
  (~line 2124): the pure checks are [`spiral_core::retry::plan`] — the item must be
  failed, no run of it in flight, and the failed run's root `run_started` span on
  file; the effect is exactly one `retry_initiated` span appended to the store, attrs
  `of_run` + `failed_ts` + an optional 200-char `note`. The state fold
  (`spiral-core/src/state.rs`) reads `retry_initiated` as `Failed → Queued`.
  Nothing creates a new work item — every span stays linked to the same one.
- **The retry is not served by the runner today.** An appended span only moves the
  folded state; nothing turns it into a queue entry. The force-start path (issue
  #141) is the one shipped mechanism that crosses the process boundary:
  `reconcile_manual_runs` (`spiral-exec/src/runner.rs`, ~line 1752) runs on the
  runner's idle pass every `FORCE_START_RECONCILE_INTERVAL_S`, reads
  `force_start::pickup` (the latest `force_started` span with no later `run_started`
  or `queued` naming it served), skips items already queued or in flight, pushes the
  job (`force_start::job` — event `manual`, delivery = the span's own id, payload
  `None`), appends `force_start::queued_span` (the served marker, ts stamped at
  least one whole second past the ticket so canonical `ts`-then-`id` order never
  resurrects it) and posts the warn-only queue-ack comment. A retry has none of
  this — that is the gap the issue's steering requirement cannot cross today.
- **The builder prompt builder** (`spiral-core/src/runner.rs`) is
  `BuilderJob::from_payload` + `render_builder_prompt`: issue material
  (`{{repo}}/{{number}}/{{title}}/{{state}}/{{author}}/{{labels}}/{{assignees}}/{{body}}`),
  the tracker-reply path (`{{comment_block}}` — the triggering comment an
  `issue_comment` payload carries, clipped to 8000), and `{{reporter_command}}`.
  The template is `factory/prompts/builder.md` (`load_builder_prompt` at the intake
  wiring, `spiral-cli/src/intake.rs` ~line 412); a placeholder the template does not
  name is simply never filled. The runner renders once per attempt in `run_one`
  (`spiral-exec/src/runner.rs` ~line 724) and appends the `run_started` span right
  before it (attrs `event`, `action`, `models`, `model`, `log`, `agent`, `issue_url`,
  `owner` — issue #121/#126/#107 facts).
- **The queued span of the webhook path** (`spiral_core::intake::queued_span`)
  records the intake-side queue record; a job's attrs ride it (`event`, `action`,
  `queued_epoch`, `owner`). `run_requeued` (issue #155) is the hot-reload hand-off,
  not an operator surface.
- **The retry endpoint's body contract** (`serve.rs` ~line 71): `RETRY_BODY_CAP` is
  64 KiB; the body may be empty or one JSON object; only the `note` key is read
  (string, trimmed, 200-char cap, silently absent otherwise). The endpoint refuses
  in-flight/bad-state with 409 (`attempt_in_flight` / `not_failed`) — the issue's
  "reject follow-up on an in-flight run" guard is already the retry's own guard.
- **The issue's "Store.Reply" is not a code anchor in this workspace** — no `Reply`
  symbol exists anywhere in `rust/` or the legacy docs. The mechanism it points at
  is the one this design reuses: the queued payload's comment/reply material feeding
  the prompt builder, and the force-start store-requeue pattern for the daemon side.

## Shipped design (the minimal slice, per the issue's scope)

1. **Pure core (`spiral_core::retry`) grows the pickup half it never had** —
   mirror of the force-start pattern, append-only, no new store kinds:
   - `FOLLOW_UP_ATTR = "follow_up"` — the attrs key carrying the operator's
     steering text, read back with `follow_up_of`.
   - `pickup(spans)`: the item's latest `retry_initiated` span while no later
     `run_started` (the attempt picked it up) or `queued` (the reconcile's own
     serve marker) follows it — idempotent by construction, exactly
     `force_start::pickup`'s semantics so cross-process serving is race-free.
   - `job(item, retry_span, payload, epoch)`: the queue entry — event/action
     `retry/retry`, delivery = the retry span's own id (unique per invocation,
     the dispatch turn-taking sees one event per request), payload = the
     prompt material the serving half built (passed in — the core stays pure),
     `force_start` stays `false` — the retry is the normal queue.
   - `queued_span(item, run, retry_span, epoch, factory)`: the intake-side serve
     marker (kind `queued`, `Stage::Intake`, attrs `run`, `event`/`action` `retry`,
     `queued_epoch`, plus `of_run`/`note`/`follow_up` copied off the retry span),
     stamped strictly after the ticket (the same one-second rule
     `force_start::queued_span` documents).
2. **The builder prompt builder reads the follow-up** (`spiral-core/src/runner.rs`):
   `BuilderJob` gains `follow_up: Option<String>`; `from_payload` reads the payload
   `follow_up` key (trimmed, non-empty, clipped like the comment at 8000) and sets
   `None` everywhere the payload does not name one; `render_builder_prompt` renders
   `{{follow_up_block}}` — the comment block's exact shape — and nothing when absent.
   `factory/prompts/builder.md` holds the placeholder ADJACENT to
   `{{comment_block}}` on one line, so a run with neither block renders
   byte-for-byte the prompt the pre-#174 factory shaped. The original issue
   material is never touched: the follow-up augments, it does not overwrite
   (the issue's pitfall list).
3. **The runner reconciles retries** (`spiral-exec/src/runner.rs`):
   `reconcile_retries` runs beside `reconcile_manual_runs` on the same idle tick —
   for every item an unserved `retry_initiated` names: skip when the item already
   waits in the queue or is the current run (the in-flight guard), otherwise
   materialize the job's payload from a live `issue()` read (the retry queues long
   after the original webhook died — a failed read serves nothing this pass, the
   next pass retries it, so the steering never reaches the prompt without the
   original context beside it), push the job (plain `push`, not elevated — a retry
   re-queues, it does not jump the line), append `retry::queued_span` (the serve
   marker) and post the warn-only ack (`queue_ack_message` shape). `run_one`
   copies the follow-up onto the `run_started` span's attrs when the material
   carries one — the steering is visible in the timeline (the issue's "recorded
   as a span" requirement).
4. **The JSON API param** (`spiral-cli/src/serve.rs`, `api_retry` only): the body
   object may carry `follow_up` — string, trimmed, non-empty, 1000-char cap (a
   short steering instruction with headroom; the note's 200-char cap and the body
   cap are unchanged) — that rides the `retry_initiated` span's attrs. Same lenient
   shape as `note` (absent, blank or non-string is no follow-up). No new route, no
   new endpoint, no changes to force-start or any other POST path.
5. **Regression tests** (mapped to the issue's acceptance list):
   - core: `pickup` served/unserved semantics; `job` derives the payload (follow-up,
     issue URL, no new item — the same item ref), `queued_span` is the served marker
     with the follow-up attr and never reorders before its ticket.
   - prompt builder: `{{follow_up_block}}` renders with both original material and
     the follow-up text when present, renders nothing when absent.
   - exec loop (`spiral-exec/tests/runner_loop_tests.rs`): the idle serve turns a
     retry span into one run of the same work item (run count grows, no new work
     item, prompt contains original material + follow-up); a served or in-flight
     retry never enqueues twice.
   - API (`spiral-cli/tests/server_contract.rs`): the retry body's `follow_up`
     lands on the `retry_initiated` span attrs; an in-flight/building item is
     refused 409; the existing no-note shape behaves exactly as before.

Pitfall answers (the issue's list): no new job (the job keeps the item; only that
item's run count grows) · no new route (the param rides the existing retry POST) ·
not lost in the trace (`retry_initiated`, `queued` and `run_started` attrs all carry
it) · not overwriting the original task (a separate prompt block beside `/{{comment_block}}` ·
in-flight rejection (the retry's own `AttemptInFlight`/`NotFailed` guards, 409).

## Out of scope (kept minimal)

- No dashboard button change (the API accepts the param; a UI affordance can follow).
- No elevated priority, no new span kinds, no store schema/migration change.
- No webhook-path change: `issue_comment` steering starts new runs as today; this
  issue is the rerun flow only.
