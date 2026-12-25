---
issue: 3931
pr: 3931
area: delivery
status: partial
date: 2026-12-25
---
# App start check before delivery, preview releases and local crash reports

A release whose desktop app cannot paint its first frame is no longer published
or installed. `scripts/release.sh preview` ships master as a preview to
the owner's machine, any number of times a day; `scripts/install.sh --preview` installs
the newest one. Users are offered one stable release a week, promoted from a preview. `spiral update` works without a
repo checkout. A crash of the desktop app leaves a report on this machine, and
nothing is sent. Releases are signed and notarized once the signing secrets exist.
