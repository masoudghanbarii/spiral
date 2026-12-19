---
issue: 197
pr: 762
area: fleet
status: shipped
date: 2026-12-16
---
# Pinned agent SDK baked into runner images with offline smoke checks (#197)

Runner images carry the agent SDK and its dependency tree, baked at build
time behind two deliberate pins: the runtime base floats at the minor level
(so security patches flow without an image rebuild) while the SDK is pinned
exactly. The build path (`scripts/images/`) refuses a pin that violates the
contract and always runs the offline smoke check against the baked tree —
in-image with networking disabled under docker, host-side otherwise.

An image is fleet-eligible only when the in-image smoke check (`loaded`, zero
fetch attempts, `checked_in_image=true`) ran on every required architecture:
an amd64-only report leaves `arm64` unverified and the image ineligible, and
a skipped, host-side or fetch-leaking report is refused with its reason.
Resolved provenance (SDK version, floating base tag, base digest) rides
`provenance.json`, the `[fleet]` image pin, sandbox labels and
`sandbox_created`/`run_started` span attributes, so run metadata names the
image a run rode and failures are attributable to one.
