title: [ADR-0001 A4] Desktop app: live run view with transcript blocks

## Context

Phase A of ADR-0001 (`docs/adr/0001-software-factory-in-rust.md`). Read section D15 first. It is the contract.

While an agent is working, the app shows what it is doing as a list of blocks, one per step, and follows the output as it grows.

## Preconditions

- The app shows the item detail ([A3] is merged).

If this is not met, post one summary saying "blocked on [A3]" and stop. Do no partial work.

## Scope

### In `spiral-core` (module `transcript`), pure

- The run log is the agent's JSON output: one JSON object per line. Lines that are not JSON also occur.
- `parse_transcript_line(line) -> Block`:
  - a JSON object with a string field `type` becomes `Block { kind: <type>, title, body, raw }`,
  - `title` is the first string value found under the keys `tool`, `name`, `title`, in that order, otherwise the `type`,
  - `body` is the first string value found under the keys `text`, `content`, `output`, `message`, `error`, in that order, otherwise empty,
  - any other line becomes a block with kind `text` and the line as body.
- `collapse(blocks) -> Vec<Block>`: consecutive `text` blocks are merged into one.
- Bodies are cut to 4000 characters, with a note stating how many characters were omitted.
- `run_log_name_matches(file_name, run, issue) -> bool`: true when the name contains `-run<run>-` and ends with `-i<issue>.log`.

### In `spiral-store`

- `find_run_log(daemon_dir, run, issue) -> Option<PathBuf>`: the newest matching file under `logs/runs/`.
- `tail_lines(path, from_offset, max_bytes) -> (Vec<String>, new_offset)`: reads complete lines only, at most `max_bytes` per call.

### In `spiral-app`

- The item detail gets a "Run" tab for the latest run. It lists the blocks with kind, title and body. Long bodies are collapsed to 6 lines with a "Show more" toggle.
- While the item is in `Building` or `Verifying`, the view reads new lines every second and stays scrolled to the end, unless the user has scrolled up. A "Follow" toggle shows and controls this.
- When no log is found the tab shows "No transcript for this run."
- At most the last 2000 blocks are kept in memory.

## Acceptance criteria

- [ ] `parse_transcript_line` handles a JSON object with `type`, a JSON object without `type`, and a plain text line, each with a unit test.
- [ ] Title and body follow the key order given above.
- [ ] `collapse` merges consecutive text blocks and leaves other blocks unchanged.
- [ ] A body longer than 4000 characters is cut and the note states the omitted count.
- [ ] `run_log_name_matches` accepts `20261210T205655Z-run11-spiral-i7.log` for run 11 and issue 7, and rejects it for run 1.
- [ ] `tail_lines` never returns a partial last line and resumes from the returned offset.
- [ ] A UI test renders three blocks and finds their titles.
- [ ] A UI test with no log finds "No transcript for this run."
- [ ] The UI thread never reads a file directly.

## Out of scope

- Sending input to a running agent.
- An embedded terminal.

## Rules for the implementing agent

- CI is `scripts/ci.sh`, and the workflow runs exactly that script. If `cargo` is on your PATH, run `scripts/ci.sh full` before you push and `scripts/ci.sh fix` to format. If it is not, push early and read the CI log; a failed run uploads `ci-artifacts` with `rustfmt.patch` (apply with `git apply`) and the regenerated `Cargo.lock`.
- Do not edit `.github/workflows/**`, `factory/invariants.toml`, `scripts/ci.sh` or `scripts/release_gate.sh`.
- Third-party crates are limited to those allowed by ADR D13.
- `spiral-core` stays free of I/O, clocks and process spawning (ADR D2).
- Use inline fixture strings in tests. Do not read real run logs in tests.
