title: [ADR-0001 C1] On-machine delivery: versioned install, health check, rollback

## Context

Delivery for ADR-0001 (`docs/adr/0001-software-factory-in-rust.md`). Read section D16 first. It is the contract.

Spiral runs on the owner's machine. Delivery is pull-based: the machine fetches a published release, installs it next to the previous versions, checks it, and switches a symlink. Rolling back is switching the symlink back.

## Preconditions

- The binary is named `spiral` and `rust/crates/spiral-cli` exists ([F1] is merged).

If this is not met, post one summary saying "blocked on [F1]" and stop. Do no partial work.

## Scope

### `scripts/install.sh [--tag <tag>] [--repo <owner/repo>] [--home <dir>] [--no-switch]`

Defaults: the latest release, `masoudghanbarii/spiral`, and `$SPIRAL_HOME` or `~/.spiral`.

1. The assets are `spiral-<tag>-macos-universal.tar.gz` and `Spiral-<tag>-macos-universal.zip`. The application archive is optional.
2. Download the assets and `SHA256SUMS` with `gh release download` into a temporary directory.
3. Verify every downloaded asset against `SHA256SUMS`. On a mismatch, stop with exit 3 and install nothing.
4. Unpack into `<home>/versions/<tag>/` (`bin/spiral`, and `Spiral.app` when present).
5. Health check: `<home>/versions/<tag>/bin/spiral --version` must print the tag without the leading `v`. On failure, remove that version directory and stop with exit 4.
6. Unless `--no-switch` is given: record the current target of `<home>/current` in `<home>/previous`, then point `<home>/current` at the new version with an atomic rename of a temporary symlink.
7. Keep the five newest version directories and remove older ones, never the current or the previous one.
8. Print one JSON line: `{"installed": "<tag>", "previous": "<tag or null>", "switched": true}`.

### `scripts/rollback.sh [--home <dir>]`

Points `<home>/current` back at the version recorded in `<home>/previous` and prints `{"rolled_back_to": "<tag>"}`. Exits 5 when there is no previous version.

### In `spiral-cli`

- `spiral --version` prints the value of the build-time environment variable `SPIRAL_VERSION` when it was set (`option_env!`), otherwise the crate version. The release workflow sets it to the tag without the leading `v`.
- `spiral update [--check]`: `--check` prints `{"current", "latest", "update_available"}` using `GitHub::releases`. Without the flag it runs `scripts/install.sh` from the installed version directory and prints its output.

### Tests and documentation

- `scripts/tests/install_test.sh`: uses a fake `gh` on `PATH` that serves fixture archives from a temporary directory. It covers a successful install, a checksum mismatch, a failed health check, the symlink switch, the rollback, and the pruning rule. CI runs every `scripts/tests/*_test.sh`.
- README section "Install and update" with the directory layout, adding `<home>/current/bin` to `PATH`, and the rollback command.

## Acceptance criteria

- [ ] A successful install creates `versions/<tag>/bin/spiral` and points `current` at it.
- [ ] A checksum mismatch exits 3 and leaves `versions/` and `current` unchanged.
- [ ] A failed health check exits 4, removes the new version directory, and leaves `current` unchanged.
- [ ] `--no-switch` installs without changing `current`.
- [ ] `rollback.sh` restores the previous version, and exits 5 when there is none.
- [ ] Pruning keeps five versions and never removes the current or previous one.
- [ ] `spiral --version` prints `SPIRAL_VERSION` when it was set at build time and the crate version otherwise, and `spiral update --check` prints the three keys.
- [ ] `scripts/tests/install_test.sh` passes in CI without network access.
- [ ] Both scripts pass `bash -n`, use `set -euo pipefail`, and quote every expansion.
- [ ] No file under `.github/workflows/` is changed.

## Out of scope

- Starting or restarting a background service.
- The reactor updating itself after a release. That uses these scripts once the release loop exists.

## Rules for the implementing agent

- CI is `scripts/ci.sh`, and the workflow runs exactly that script. If `cargo` is on your PATH, run `scripts/ci.sh full` before you push and `scripts/ci.sh fix` to format. If it is not, push early and read the CI log; a failed run uploads `ci-artifacts` with `rustfmt.patch` (apply with `git apply`) and the regenerated `Cargo.lock`.
- Do not edit `.github/workflows/**`, `factory/invariants.toml`, `scripts/ci.sh` or `scripts/release_gate.sh`.
- Third-party crates are limited to those allowed by ADR D13.
- Shell scripts must pass `bash -n` and the script tests in CI.
