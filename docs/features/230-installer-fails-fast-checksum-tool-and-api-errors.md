---
issue: 230
pr: 540
area: delivery
status: shipped
date: 2026-12-15
---
# Installer fails fast: checksum-tool pre-flight and actionable GitHub API errors

The on-machine installer now refuses to start before it can verify what it
downloads: with neither `sha256sum` nor `shasum` on PATH it exits
immediately with a message naming both tools and where to get one, and no
release archive is fetched. When GitHub limits (403/429) or a server error
(5xx) blocks the release lookup, the installer says exactly what happened
in plain words — rate limits get a `--tag` pin-the-release fallback, server
errors get a retry suggestion — instead of a bare HTTP code or silence. The
factory definition's merge-semantics comments are now anchored to the
pipeline code by a CI lint, so the documentation drift that once misled
operators fails the build.
