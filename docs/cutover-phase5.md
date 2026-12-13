# The Phase 5 cutover: the Python daemon → `spiral intake` + the Rust runner

ADR-0001 Phase 5, issue #41 (**this document is the deliverable's map —
the code is in `factory/prompts/`, `rust/crates/spiral-core/src/runner.rs`,
`rust/crates/spiral-exec/src/{agent,runner}.rs` and
`rust/crates/spiral-cli/src/{intake,report}.rs`**).

Phase 4 ported the reactor and the engine (#39, #37). Phase 5 moves the
last Python surface — the issue-agent daemon that picked webhook events
up, rendered the builder prompt, ran the model chain, and reported on the
issue — into the Rust tree, and retires the daemon's runtime role.

## 1. What moves, piece by piece

| Python daemon surface | Rust home |
| --- | --- |
| Builder prompt template (`factory/prompts/builder.md`) | Same path — the file *is* the template (no code copy). |
| The comment wording, the phase icons, the marker | `spiral-core::runner` (`Phase`, `report_comment`, the span constructors). Pure: no file, network, process or clock. |
| `_spawn`/`run_chain` — the worktree, the transcript, the model chain | `spiral-exec::agent` (`OpenCodeRunner::run_build`) + `spiral-core::runner` (`next_model`, `BuilderJob`, `render_builder_prompt`). |
| The job loop — labels, assignees, comments, the trail | `spiral-exec::runner` (`run_one`, `serve`, `JobQueue`). |
| The queue-side visibility (`_queue_ack_message`) | `spiral-exec::runner::queue_ack_message`, posted by the intake when a job is wired in (issue #41). |
| `agent-report.sh` | `spiral report <num> <phase> [message...]` (`spiral-cli::report`), the template's `{{reporter_command}}`. |
| The smee relay loop (already Rust from issue #40) | `spiral-cli::intake`, now handing queued jobs to the runner thread. |

`agent-report.sh` remains readable, but the shipped runner no longer
calls it: the builder's environment now carries `SPIRAL_*` names
(below), and `spiral report` reads them.

## 2. Configuration — the factory is the only source

`factory/factory.toml` (validated against `factory/invariants.toml`):

```toml
[modes]
intake = "on"          # the capability gate (issue #40)

[budgets]
run_minutes = 40       # each chain attempt's enforced limit

[models]
chain = ["anthropic-..., ..."]   # "" = the builder's default model
```

`$SPIRAL_HOME`/`local.toml` (never committed):

```toml
[intake]
relay_url = "https://smee.io/…"
hook_secret = "…"

agent_login = "masoudghanbarii"      # runs are assigned to this login
agent_run_label = "agent-run"        # the in-flight label
marker = "<!-- issue-agent:autonomous-run -->"

[repos]
"masoudghanbarii/spiral" = "/Users/hmac/repositories/spiral"
```

`[repos]` maps a watched repo's full name to an **existing checkout**;
a repo without an entry never starts (no label, no comment, no span —
`RunOutcome::NoCheckout`). The runner's binary is `opencode_path` when
the file names one, else `opencode` from `PATH`.

The builder prompt lives at `factory/prompts/builder.md`; a factory
without it leaves the runner unwired (the intake still judges and
queues — it just runs nothing, and says so once on stderr).

## 3. Runtime shape

- `spiral intake` runs two threads: the SSE loop (issue #40) and a
  runner thread (`spiral-exec::runner::serve`) parked on a shared
  [`JobQueue`]. One job at a time. A run id is assigned **at enqueue
  time** — the daemon assigned ledger ids at run time, which could
  collide; a queued job is guaranteed a unique id from the moment its
  ack is posted.
- A wired queue's every push posts the queued-ack comment
  (`⏭ … position N in queue · current: …`), warn-only: a failed
  comment never unqueues a job, and a failed anything never stops the
  loop.
- The chain walk: each attempt runs under `run_minutes × 60` seconds
  (the timeout kill's exit code is 124, and a run ending on a 124
  records `status = "timeout"` in its `run_finished` span). A non-zero
  attempt appends `agent_exit` **and** `model_retry`, and — only when a
  next chain entry exists — posts the fallback warning comment. The
  first zero-exit attempt ends the run.
- Every run adds `agent-run` + `agent_login` before its start comment
  and removes both afterwards, in every outcome.
- The done comment checks whether the agent landed its own `· summary`
  comment (a body containing `· run <id> ·` and `· summary`) and whether
  the issue closed mid-run; both colour the final note.

## 4. Deliberate differences from the daemon (all tests pin them)

1. **Transcript naming.** The daemon posted `issue-agent/logs/runs/<tag>.log`;
   the Rust runner posts `spiral/runs/<name>` — in the comments *and*
   in the `run_started` span's `log` attribute, consistently. The real
   file is `<SPIRAL_HOME>/runs/<name>`.
2. **Elapsed warnings.** The daemon's watchdog warned mid-flight
   (≥10 min in flight, every 10 min after, log-only). The Rust loop is
   synchronous per job; the same warnings are emitted **post-hoc**,
   once per whole ten-minute mark the attempt crossed, stamped at the
   moment each mark came due. Log-only still; the loop never kills a
   still-running attempt on a warning.
3. **Run ids.** Per-process counter seeded at 1, assigned at enqueue.
   A restarted runner folds by the store's ts windows, so ids only need
   uniqueness within a process while the trail stays append-only.
4. **Environment names.** The builder's child gets `SPIRAL_RUN_ID`,
   `SPIRAL_MODEL`, `SPIRAL_REPO`, `SPIRAL_MARKER` (the daemon's
   `ISSUE_AGENT_*` spellings keep working as `spiral report` fallbacks
   for the cutover window; `ISSUE_AGENT_RUN_ID` falls back to 0 like
   the daemon's).
5. **`model_retry` on the last attempt.** The daemon logged a retry
   span after every non-zero attempt; kept verbatim — even when the
   chain ends there (the failure then folds `Outcome::Failed` from
   `Building`, same as before).

## 5. The cross-definition intake registry — one event, one run (issue #127)

Several checkouts can sit in one `[repos]` table (one per machine, one
per branch of work, an old daemon checkout beside a new `spiral intake`
one). Every one of them judges the same webhook relay, and the gates
alone stop nothing: two definitions would queue the same event and
start two runs for it. The intake registry is the single source of
truth that keeps one run per event across every definition of a local
home — and the routing table that says whose event it is in the first
place.

### 5.1 `[intake_routing]` — what this definition claims

In `factory/factory.toml`, next to the `[[target]]` tables:

```toml
[intake_routing]
repos = ["masoudghanbarii/spiral"]   # the watched repos it claims
labels = []                          # the issue labels it claims
comment_patterns = []                # the comment substrings it claims
```

Every declared list must match, together (AND): a repos-only section
claims only those repos' events; a labels-only section claims only
issue events carrying one of its labels; a comment-patterns-only
section claims only comment events whose body contains one of its
substrings (an `issues.*` event has no body to match, so it is never
routed there). A list left empty or absent claims everything on its
dimension. The section left out entirely keeps the old meaning — the
factory claims everything its `[[target]]` tables watch.

`spiral factory check` validates the section with the rest of the
factory: a `repos` entry that is not a `[[target]]`, an empty entry or
a repeated one is an error, never a silent narrowing. At load time the
daemon also compares its definition with every checkout the local
home's `[repos]` table names, printing a warning per real overlap (two
wildcard definitions of one repo; two routings one event could
satisfy) and for a sibling whose `factory/factory.toml` does not
parse. Warnings never stop the run — the registry keeps every event
single-claimed either way — but drift never passes silently.

### 5.2 The claim, and `spiral intake claims`

After an event passes every gate and before anything is queued, the
daemon claims the event's identity key
`{owner/repo}#{issue}:{event}:{action}` — a comment event adds its
comment id, falling back to the body's FNV-1a hash when the payload
carries no id. The key is delivery-id-independent, so one origin event
relayed twice never becomes two runs.

The first claim for a key is the authority, forever: the winner queues
its job, every other definition is held with a `claimed_elsewhere` span
naming the claimant — whatever it routes, whenever it asks, even after
the losing definition removed or rewrote its `[intake_routing]`. The
claims live in `$SPIRAL_HOME/intake/claims.jsonl`, appended one record
per claim, never rewritten, never removed; a re-claim appends nothing.

Inspect the registry at any time:

```bash
spiral intake claims                       # every claim, newest last, with the count
spiral intake claims "masoudghanbarii/spiral#41:issues:opened"
```

The one-key form answers what a script can act on: exit 0 claimed, 1
unclaimed.

## 6. The cutover runbook

1. Ship this issue's PR and release as any other (#41's own checklist).
2. On the runner machine: `git pull` each checkout named under
   `[repos]`; install the new release (`scripts/install.sh`).
3. Fill `$SPIRAL_HOME/local.toml` with `[intake]`, `agent_login`,
   `marker` and `[repos]` (above). Verify with `spiral factory check`
   and one manual `spiral report` smoke call (§7).
4. Stop the daemon and **disable its autostart** (launchd/systemd unit
   off) — both loops on one relay double-processes every event.
5. `spiral intake` (or its new unit). Watch for the first real event:
   the `queued` span, the ack comment, then the runner's start comment.
6. Check `spiral score` and `spiral serve` read the new spans
   (`run_started`/`agent_exit`/`model_retry`/`run_elapsed_warning` are
   builder-stage spans; `run_finished` is fleet-level).

Rollback: stop `spiral intake`, restart the daemon's unit. The daemon
returns to its own `config.json` (the factory stays untouched — the
daemon never read `factory.toml` for its chain; #39 aligned the two
files' values, not their readers). The `spiral/runs` transcripts left
behind are inert files, and the trace store keeps folding both trails.

## 7. The reporter (`spiral report`) — manual check

The builder's template calls `spiral report <num> <phase> <message>`
with the environment the runner set. To exercise it by hand:

```bash
SPIRAL_REPO=masoudghanbarii/spiral SPIRAL_RUN_ID=0 SPIRAL_MODEL="" \
  spiral report 41 progress "cutover smoke test"
```

Exit 0 on a posted comment, 2 otherwise (missing repo env, unknown
phase, gh failing). The comment shape, icon table and trailing marker
are `spiral-core::runner::report_comment`'s — the same bytes the daemon
wrote, minus the shell.

## 8. What is *not* in this cutover

- The verifier, scorer, release executor and engine analysis — already
  Rust (issues #26–#39).
- `spiral ingest`'s legacy daemon log reader — stays, so the old log
  corpus keeps folding into the trace store.
- Mid-flight kill-repair (dirty-checkout rescue): the builder prompt's
  step 4 handles it inside the agent, as the daemon's did.
