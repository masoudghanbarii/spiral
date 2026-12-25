---
issue: 3783
pr: 3788
area: ui
status: shipped
date: 2026-12-24
---
# Install the GPUI shell as Spiral Dev

`scripts/install-dev-app.sh` builds the GPUI shell and installs it as
`~/Applications/Spiral Dev.app`, with its own name and identifier. The released
Spiral.app is not touched, and both read the same trace store.
