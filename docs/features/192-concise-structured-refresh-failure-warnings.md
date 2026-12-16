---
issue: 192
pr: 766
area: ui
status: shipped
date: 2026-12-16
---
# Concise structured refresh-failure warnings, cached fleet survives failures

When a task refresh fails — a gateway's HTML error page, a firewall's
deny page or an unreadable store — the desktop app's toast, the manual
run's answer and the trace warnings now show one short structured line:
what kind of failure, the HTTP status, the endpoint and page's plain
text (its title, or the API's own message), never raw markup, and a
capped length no matter how large the error page was. An HTML deny page
is kept apart from a real permission refusal, so a gateway's 403 page
retries while the API's own permission error parks. And when a refresh
cannot read the store, the fleet view keeps everything it had — it
never blanks over the cached task data — while the toast names the
staleness until the next successful refresh.
