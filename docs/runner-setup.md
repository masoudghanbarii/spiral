# Running Spiral's CI on your own machine

Spiral's CI is one script, `scripts/ci.sh`. The GitHub workflows call that script and nothing else, so there are two ways to run CI locally. Both are owner tasks (ADR-0001, D11 and D16).

## 1. By hand

```bash
scripts/ci.sh full
```

```bash
scripts/ci.sh fast
```

```bash
scripts/ci.sh fix
```

`full` is what a pull request runs. `fast` is what a push to `master` runs. `fix` applies `rustfmt`.

Requirements: `bash`, `git`, a Rust toolchain from [rustup](https://rustup.rs) (the version comes from `rust/rust-toolchain.toml` when that file exists), and either `uv` or Python 3.11 or newer.

## 2. As the runner for every pull request and merge

This mirrors the parent project's setup: a self-hosted GitHub Actions runner on the machine picks up each workflow run. GitHub only schedules the job and shows the result.

1. Install the Rust toolchain for the user the runner runs as: follow <https://rustup.rs>, then `rustup component add rustfmt clippy`.
2. Register a runner for this repository: GitHub, repository **Settings**, **Actions**, **Runners**, **New self-hosted runner**. Give it the label `hmac` (or reuse the label of your existing runners). Install it as a service so it survives a reboot (`./svc.sh install` and `./svc.sh start` in the runner directory). A runner registered for another repository does not serve this one; each repository under a personal account needs its own registration.
3. Point the workflows at it by setting the repository variable `CI_RUNNER` to a JSON list of labels:

   ```bash
   gh variable set CI_RUNNER --repo masoudghanbarii/spiral --body '["self-hosted","hmac"]'
   ```

4. Check it: open a pull request, or run `gh workflow run ci.yml --repo masoudghanbarii/spiral`, and confirm the `checks (full)` job is picked up by your runner.

To go back to GitHub-hosted runners, delete the variable:

```bash
gh variable delete CI_RUNNER --repo masoudghanbarii/spiral
```

While `CI_RUNNER` is unset, CI and the release build run on GitHub-hosted runners and the delivery job is skipped.

## What runs where once `CI_RUNNER` is set

| Workflow | Job | Effect on the machine |
|---|---|---|
| `ci.yml` | `checks`, `ci ok` | builds and tests the pull request's code. The build cache lives in `~/.cache/spiral-ci/target`. |
| `guard.yml` | `frozen paths` | reads the list of changed files through the API. Never checks out pull-request code. |
| `release.yml` | `release gate`, `build and publish` | builds the release binaries and uploads them to the GitHub Release. |
| `release.yml` | `deliver to this machine` | runs `scripts/install.sh`, checks `spiral --version`, moves the `deployed` tag, and runs `scripts/rollback.sh` if the check fails. |

## Releasing

```bash
scripts/release.sh v0.2.0
```

This runs the full CI on master's tip (unless a green dispatched run already exists for it), checks the release gate, and creates the GitHub Release. `release.yml` then builds the macOS archives, attaches them with `SHA256SUMS`, and delivers to this machine once `scripts/install.sh` exists.

## Safety notes

- A self-hosted runner executes the code of every pull request in this repository as your user. Keep the repository private, and do not accept pull requests from forks.
- `scripts/ci.sh`, `scripts/release_gate.sh`, `scripts/release.sh`, the workflows and `factory/invariants.toml` are frozen for agents. `guard.yml` fails any pull request from an `agent/*` branch that touches them.
- If the runner is offline, jobs wait in the queue for up to 24 hours and then fail. Agent pull requests do not merge during that time.
