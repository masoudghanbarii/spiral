---
issue: 228
pr: 542
area: ui
status: shipped
date: 2026-12-15
---
# The dock icon stays the spiral while the app runs

Opening Spiral no longer swaps the Dock logo for a foreign mark: the
window pins the design-system app icon (the same dark plate the `.app`
bundle ships) as the viewport icon eframe applies, in the plain
`cargo run -p spiral-app` run and the `--gallery` run alike. The logo
reads the same while the app is closed, running from cargo, and running
from the bundle.
