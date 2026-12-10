title: [ADR-0001 D2] Rust runner: agent spawn, model chain, timeout, reporter, cutover guide

## Context

Phase 5 of ADR-0001 (`docs/adr/0001-software-factory-in-rust.md`). Read sections D1 and D9 first. They are the contract.

The runner is the second half of the Python daemon: it takes a queued job and runs the builder agent. After this issue the factory can run without the Python daemon. The owner decides when to switch.

## Preconditions

- `spiral intake` exists ([D1] is merged).
- `docs/adr/0001/assets/daemon-snapshot/` exists on the default branch, including the daemon's current builder prompt and reporter script.

If either is not met, post one summary saying what is missing and stop. Do no partial work.

## Scope

### Prompt template

`factory/prompts/builder.md`: the builder prompt from the daemon snapshot as a template, with placeholders for the repo, issue number, title, state, author, labels, body, triggering comment and reporter command. The wording of the rules is unchanged.

### In `spiral-core` (module `runner`), pure

- `render_builder_prompt(template, job, max_chars) -> String`.
- `worktree_name(issue, now) -> String` in the form `issue-<n>-<yymmddHHMMSS>`.
- `next_model(chain, attempts) -> Option<&str>`.
- `report_comment(phase, run, model, message, marker) -> String` for the phases `queued`, `start`, `progress`, `warn`, `summary`, `done` and `fail`. Every comment ends with the marker.
- Span constructors for `run_started`, `model_retry`, `agent_exit`, `run_finished` and `run_elapsed_warning`, with the same attribute names the daemon uses, so the existing fold and scorecards work unchanged.

### In `spiral-exec`

- `AgentRunner` gains `run_build(repo_dir, worktree, model, prompt, timeout_s) -> Result<AgentExit, AgentError>`. `OpenCodeRunner` runs `opencode run --auto --archived --format json --worktree <name> -m <model> <prompt>` in the repo checkout, writes the full output to `$SPIRAL_HOME/runs/<ts>-run<id>-<repo>-i<n>.log`, and kills the whole process group on timeout.
- Extend `trait GitHub` with `add_label`, `remove_label`, `add_assignee` and `remove_assignee`.
- The run loop takes one job at a time. It adds the `agent-run` label and the assignee, posts the `start` comment, tries each model in the chain until one exits with 0, posts `warn` on fallback, then `done` or `fail`, and removes the label and assignee in every case.
- Checkout paths per repo come from `$SPIRAL_HOME/local.toml` (`[repos]`).

### In `spiral-cli`

- `spiral report <issue> <phase> [message]` posts a reporter comment for the current run, using the environment variables `SPIRAL_RUN_ID`, `SPIRAL_MODEL` and `SPIRAL_REPO`.
- `spiral intake` starts the runner when `[modes] intake = "on"`.

### Documentation

`docs/cutover-phase5.md`: the steps for the owner to switch from the Python daemon to `spiral intake` and to switch back, including a launchd property list template and the checks to run after the switch.

## Acceptance criteria

- [ ] `factory/prompts/builder.md` exists, and `render_builder_prompt` fills every placeholder and respects `max_chars`.
- [ ] With `FakeAgentRunner`: a first model that fails and a second that succeeds produce `run_started`, `model_retry`, `agent_exit` and `run_finished` with status `success`, plus one `warn` comment.
- [ ] When every model fails, `run_finished` has a failure status and a `fail` comment is posted.
- [ ] A timeout produces the status `timeout`.
- [ ] The label and assignee are removed after success, failure and timeout.
- [ ] Every reporter comment ends with the marker.
- [ ] Spans from the Rust runner fold to the same states and scorecards as the equivalent daemon spans. A test proves it with paired fixtures.
- [ ] Only one job runs at a time.
- [ ] `docs/cutover-phase5.md` covers switching over, switching back, and the checks after the switch.
- [ ] No test spawns a process or uses the network.

## Out of scope

- Performing the cutover.
- Running more than one agent at a time.

## Rules for the implementing agent

- CI is `scripts/ci.sh`, and the workflow runs exactly that script. If `cargo` is on your PATH, run `scripts/ci.sh full` before you push and `scripts/ci.sh fix` to format. If it is not, push early and read the CI log; a failed run uploads `ci-artifacts` with `rustfmt.patch` (apply with `git apply`) and the regenerated `Cargo.lock`.
- Do not edit `.github/workflows/**`, `factory/invariants.toml`, `scripts/ci.sh` or `scripts/release_gate.sh`.
- Third-party crates are limited to those allowed by ADR D13.
- `spiral-core` stays free of I/O, clocks and process spawning (ADR D2).
