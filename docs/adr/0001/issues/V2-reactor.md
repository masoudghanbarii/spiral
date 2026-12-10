title: [ADR-0001 V2] Reactor: spiral run with decide, execute, idempotency and capability modes

## Context

Phase 2 of ADR-0001 (`docs/adr/0001-software-factory-in-rust.md`). Read sections D5 and D10 first. They are the contract.

This issue adds the loop that turns Spiral from an observer into an actor: ingest, fold, decide, execute. The only action it performs for now is setting the `spiral/verify` commit status to `pending` when a pull request opens. Later issues add more actions to the same machinery.

## Preconditions

- `spiral-core` has the `factory` module ([F5] is merged).
- `spiral-exec` has the `github` and `ingest_github` modules ([F6] is merged).

If either is not met, post one summary saying what is missing and stop. Do no partial work.

## Scope

### In `spiral-core` (module `decide`), pure

- `Capability` enum: `Verify`, `Release`, `Rollback`, `Improve`.
- `Action` enum, for now with one variant: `SetStatus { item, repo, sha, context, state, description }`, where `state` is `pending`, `success`, `failure` or `error`.
- `Action::capability()` and `Action::key() -> String`. The key of `SetStatus` is `status:<repo>:<sha>:<context>:<state>`.
- `effective_mode(base: Mode, capability, spans, promote_after) -> Mode`:
  - `Off` and `On` are returned unchanged.
  - For `Shadow`: look at the spans with kind `action_shadow` or `contradiction` whose `attrs.capability` matches, in `ts` order. Count the `action_shadow` spans after the last `contradiction`. Return `On` when the count is at least `promote_after`, otherwise `Shadow`.
- `decide(views, done_keys, factory) -> Vec<Action>`: for every item in `Verifying` with a `head_sha`, emit `SetStatus` with context `spiral/verify`, state `pending` and description `waiting for verification`, unless its key is in `done_keys`.

### In `spiral-exec`

- Extend `trait GitHub` with `set_status(repo, sha, context, state, description) -> Result<(), GhError>`. `GhCli` implements it with `gh api repos/<repo>/statuses/<sha>`. `FakeGitHub` records the calls.
- Module `executor`: `execute(action, mode, store, gh, now, factory_version) -> Outcome`:
  - mode `Off`: do nothing, return `Skipped`.
  - mode `Shadow`: append a span with kind `action_shadow` and perform no effect.
  - mode `On`: perform the effect. On success append `action_done`. On error append `action_failed` with `attrs.error`.
  - Every action span has stage `verify`, source `spiral`, and `attrs` with `key`, `capability` and the action's fields. Its `id` is `span_id("spiral", "<kind>:<key>:<attempt>")`.
  - An action whose key already has an `action_done` or `action_shadow` span is not executed again.
  - An action with three `action_failed` spans gets one `action_abandoned` span and is not tried again.

### In `spiral-cli`

`spiral run [--once] [--interval <seconds>]` (default interval 30):

1. Load the factory. On a load error, print it and exit 2.
2. Ingest the daemon log and GitHub.
3. Fold every item.
4. Collect the keys with `action_done`, `action_shadow` or `action_abandoned` spans, then call `decide`.
5. Execute each action with the effective mode of its capability.
6. Print one JSON line to stderr: `{"ts", "items", "actions", "done", "shadow", "failed"}`.
7. Sleep for the interval and repeat. With `--once`, exit after one pass.

An error while handling one item is logged and does not end the loop.

## Acceptance criteria

- [ ] `decide` and `effective_mode` are pure functions in `spiral-core`.
- [ ] An item in `Verifying` with a head SHA produces exactly one pending `SetStatus`, and none when its key is already done.
- [ ] Items in any other state produce no action.
- [ ] `effective_mode` returns `On` after `promote_after` shadow actions, and `Shadow` again when a `contradiction` span follows them.
- [ ] In mode `Shadow` the executor appends `action_shadow` and makes no GitHub call (asserted with `FakeGitHub`).
- [ ] In mode `On` the executor calls `set_status` once and appends `action_done`.
- [ ] Executing the same action twice performs the effect once.
- [ ] A failing `set_status` appends `action_failed`, and after three failures `action_abandoned`, with no further attempts.
- [ ] `spiral run --once` performs one pass and exits 0. With an invalid factory file it exits 2.
- [ ] No test spawns a process or uses the network.

## Out of scope

- The verifier agent and the success or failure status (that is [V3]).
- Release, rollback and improvement actions.

## Rules for the implementing agent

- CI is `scripts/ci.sh`, and the workflow runs exactly that script. If `cargo` is on your PATH, run `scripts/ci.sh full` before you push and `scripts/ci.sh fix` to format. If it is not, push early and read the CI log; a failed run uploads `ci-artifacts` with `rustfmt.patch` (apply with `git apply`) and the regenerated `Cargo.lock`.
- Do not edit `.github/workflows/**`, `factory/invariants.toml`, `scripts/ci.sh` or `scripts/release_gate.sh`.
- Third-party crates are limited to `serde`, `serde_json` and `toml` (ADR D13).
- `spiral-core` stays free of I/O, clocks and process spawning (ADR D2).
