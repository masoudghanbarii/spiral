---
issue: 2021
pr: 2089
area: core
status: shipped
date: 2026-12-21
---
# notification dispatcher with resolver-based retry accounting

The notification dispatcher ensures transient lookup misses don't exhaust retry budgets. It classifies recipient resolution into three outcomes: confirmed-missing (terminal), transient (retry without consuming budget), and resolved (proceed to delivery). Only real delivery failures consume the per-message retry budget; transient resolver errors retry indefinitely without decrementing budget. Budget-exhausted messages park rather than vanish, preserving re-inspectability. Message budgets are separate from verifier retry budgets, preventing one work item's starvation from silently dropping its notifications.