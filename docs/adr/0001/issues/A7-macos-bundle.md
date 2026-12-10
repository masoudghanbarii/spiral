title: [ADR-0001 A7] Package the desktop app as a macOS application bundle

## Context

Phase A of ADR-0001 (`docs/adr/0001-software-factory-in-rust.md`). Read sections D15 and D16 first. They are the contract.

The release workflow builds the `spiral-app` binary on a macOS runner. It then calls `scripts/bundle-macos.sh` when that script exists. This issue writes the script. It changes no workflow.

## Preconditions

- `rust/crates/spiral-app` exists ([A1] is merged).

If this is not met, post one summary saying "blocked on [A1]" and stop. Do no partial work.

## Scope

`scripts/bundle-macos.sh <app-binary> <version> <out-dir>`:

1. Fail with exit 2 and a usage line when an argument is missing or the binary does not exist.
2. Create `<out-dir>/Spiral.app/Contents/{MacOS,Resources}`.
3. Copy the binary to `Contents/MacOS/Spiral` with mode `0755`.
4. Write `Contents/Info.plist` with `CFBundleName` `Spiral`, `CFBundleDisplayName` `Spiral`, `CFBundleIdentifier` `io.spiral.app`, `CFBundleExecutable` `Spiral`, `CFBundlePackageType` `APPL`, `CFBundleShortVersionString` and `CFBundleVersion` set to the version without a leading `v`, `CFBundleIconFile` `Spiral`, `LSMinimumSystemVersion` `12.0`, `NSHighResolutionCapable` true.
5. Build `Contents/Resources/Spiral.icns` from `docs/assets/spiral-logo.png` with `sips` and `iconutil` when both tools exist. When they do not, skip the icon and print a warning.
6. Sign ad hoc with `codesign --force --deep --sign -` when `codesign` exists.
7. Print the bundle path as the last line.

The script uses `set -euo pipefail`, quotes every expansion, and works from any working directory.

Add `scripts/tests/bundle_macos_test.sh`: runs the script with a dummy executable in a temporary directory and checks the layout, the executable bit and the version strings in `Info.plist`. It must pass on both macOS and Linux; where `sips`, `iconutil` or `codesign` are missing, the icon and signing steps are skipped. CI runs every `scripts/tests/*_test.sh`.

Add a "Install the desktop app" section to the README: download the application archive from the release, unpack it, move `Spiral.app` to `~/Applications`, and how to clear the quarantine attribute for an app that is signed ad hoc.

## Acceptance criteria

- [ ] The script exits 2 with a usage line on missing arguments and on a missing binary.
- [ ] The bundle has `Contents/MacOS/Spiral` (executable), `Contents/Info.plist` and `Contents/Resources/`.
- [ ] `Info.plist` contains every key listed above, and the version has no leading `v`.
- [ ] The script succeeds on a system without `sips`, `iconutil` and `codesign`, and prints a warning for each skipped step.
- [ ] `scripts/tests/bundle_macos_test.sh` exists, is executable, and passes in CI.
- [ ] `bash -n scripts/bundle-macos.sh` reports no error.
- [ ] The README explains how to install the app.
- [ ] No file under `.github/workflows/` is changed.

## Out of scope

- Developer ID signing and notarisation.
- A disk image.

## Rules for the implementing agent

- Do not edit `.github/workflows/**`, `factory/invariants.toml`, `scripts/ci.sh` or `scripts/release_gate.sh`.
- Shell scripts must pass `bash -n` and the script tests in CI.
