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

Pull-request shards (docs/adr/0003, 2026-12-25) run `lint`, `cargo` and `tests` — the same
entry point, just scoped; their union is `full`:

```bash
scripts/ci.sh lint    # parse/format/token checks, no compile
scripts/ci.sh cargo   # cargo check + clippy + lockfile + factory
scripts/ci.sh tests   # cargo test + script tests + pytest
```

### 2. A second runner (spiral-hmac-2, 2026-12-25)

Jobs balance by label, so a second runner needs no workflow change:

```bash
TOKEN=$(gh api repos/masoudghanbarii/spiral/actions/runners/registration-token -q .token)
mkdir -p ~/actions-runner-spiral-2 && cd ~/actions-runner-spiral-2
curl -sL -o runner.tar.gz https://github.com/actions/runner/releases/download/v2.339.1/actions-runner-osx-arm64-2.339.1.tar.gz
sha256sum runner.tar.gz # expect 7858ee3f0b31047857e4d2a5ab1858ac57dc585152033cc3c806434376826962
tar xzf runner.tar.gz
./config.sh --url https://github.com/masoudghanbarii/spiral --token "$TOKEN" \
  --name spiral-hmac-2 --labels self-hosted,hmac,macOS,ARM64 --work _work --unattended
./svc.sh install
# IMPORTANT: give runner 2 its OWN cargo cache so concurrent builds never
# share one target dir (lock contention):
echo 'export CARGO_TARGET_DIR=$HOME/.cache/spiral-ci/target-2' >> ~/actions-runner-spiral-2/env
# Watch-and-drain (ADR-0003 #2): if swap stays above ~24 GB or load >30 with
# both runners active, retire runner 2 until the burst passes:
#   launchctl unload ~/Library/LaunchAgents/actions.runner.masoudghanbarii-spiral.spiral-hmac-2.plist
```

Status 2026-12-25: the registration token endpoint returned 404 for BOTH repos
(after one success); recheck the `gh api … registration-token` call above — it
may need a PAT with fine-grained `administration:write` for Actions (the
keyring token's scope list no longer includes runner administration).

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

A preview goes out the same way, and is never delivered to this machine or offered by `spiral update`. Install one with `scripts/install.sh --preview`:

```bash
scripts/release.sh v0.2.0-preview.1
```

### Signing and notarization

Releases are signed ad hoc until these secrets exist. Set all five together. It needs an Apple Developer Program membership. From then on a release that cannot be signed or notarized fails; it never falls back.

| Secret | What it is |
|---|---|
| `MACOS_CERT_P12` | the "Developer ID Application" certificate with its private key, exported as `.p12`, base64 |
| `MACOS_CERT_PASSWORD` | the password of that export |
| `NOTARY_KEY_P8` | the text of an App Store Connect API key (`.p8`, role Developer) |
| `NOTARY_KEY_ID`, `NOTARY_ISSUER_ID` | the ids shown next to that key |

```bash
base64 -i certificate.p12 | gh secret set MACOS_CERT_P12
```

## Safety notes

- A self-hosted runner executes the code of the pull requests it picks up as your user. The repository is public, so pull requests from forks must never reach it. Three layers keep them out:
  1. **Approval for everyone outside.** Settings, Actions, General, "Approval for running fork pull request workflows": require approval for all external contributors. Nothing runs until you approve it. Read the workflow changes before you do.
  2. **`ci.yml`** sends every fork's jobs to GitHub-hosted runners, whoever opened the pull request.
  3. **`scripts/runner-job-guard.sh`** on the machine. A fork can edit `ci.yml` in its own pull request, but not this. GitHub runs it before each job and it refuses outside pull requests. Install a copy outside any checkout, once per runner, while the runner is idle:

     ```bash
     install -m 0755 scripts/runner-job-guard.sh ~/.spiral-runner-job-guard.sh
     echo "ACTIONS_RUNNER_HOOK_JOB_STARTED=$HOME/.spiral-runner-job-guard.sh" >> ~/actions-runner-spiral/.env
     cd ~/actions-runner-spiral && ./svc.sh stop && ./svc.sh start
     ```
- `scripts/ci.sh`, `scripts/release_gate.sh`, `scripts/release.sh`, the workflows and `factory/invariants.toml` are frozen for agents. `guard.yml` fails any pull request from an `agent/*` branch that touches them.
- If the runner is offline, jobs wait in the queue for up to 24 hours and then fail. Agent pull requests do not merge during that time.

## Contributor-attribution hygiene

Claude Code's harness appends `Co-authored-by: Claude Code <noreply@anthropic.com>` to the commits its builder makes. The noreply email maps to the "claude" GitHub account, which adds a *claude* entry to the repository's Contributors list beside the humans of record.

**Per-commit scrub (recommended).** `.githooks/commit-msg` strips that trailer from every new commit inside this repository, wherever the checkout lives. Wire it once per builder machine so every clone — the shared checkout, every `wt/<name>` worktree, and any ship worktree — inherits it (worktrees share the parent's `core.hooksPath`):

```bash
git config --global core.hooksPath /absolute/path/to/this/repo/.githooks
```

The hook guards itself: outside masoudghanbarii/spiral checkouts it exits without touching the message, so a global wiring is safe on a machine that also ships other repositories. It fails open — hook tooling must never block a commit.

**One-time history cleanup (owner only, deliberate).** Removing the *claude* entry from the Contributors list requires rewriting the nine trailers already in history and force-pushing `master` — there is no PR-shaped way to erase history, so this runs from the owner's own credentials:

```bash
# 1. pause the factory watchers (board bridge + issue-agent) so nothing
#    commits or queues while history moves;
# 2. from a clean clone:
git clone --filter=blob:none git@github.com:masoudghanbarii/spiral.git spiral-rewrite
cd spiral-rewrite
printf 'Co-authored-by: Claude Code <noreply@anthropic.com>==>\n' > /tmp/replace.txt
git-filter-repo --force --replace-message /tmp/replace.txt
# 3. verify: git log --grep='Co-authored-by: Claude' -i → zero hits
# 4. push with force (the branch tip moves), then re-clone the factory checkouts
git push origin master --force --force-with-lease
# 5. resume the factory watchers
```

Expectations: every commit after the first rewritten trailer gets a new SHA (issue references, run ledgers and PR association go stale — keep the shipping evidence before rewriting), and the Contributors graph drops *claude* on its next recalculation.
