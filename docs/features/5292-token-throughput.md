---
issue: 5292
pr: 5333
area: runs
status: partial
date: 2026-12-30
---
# Token counts and decode speed on run scorecards

A finished run shows its input and output tokens and how many tokens a second the
model generated, on the dashboard, in `/api/scorecards`, in `spiral score` and on the
desktop scorecard line. The speed includes thinking tokens, and so does the output count. The figures
are the ones opencode reports; tool time is left out, and a run with too little to time
shows no rate. Subagent turns are not counted.
