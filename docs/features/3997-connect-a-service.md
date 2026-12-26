---
issue: 3997
pr: 4347
area: factory
status: shipped
date: 2026-12-26
---
# Connect a service and grant it per project

`spiral connect` signs in to GitHub, GitLab, Jira, Linear or Slack, or takes a key
made by hand, and keeps the key in the system's keychain. Scopes are shown before
anything is asked, each connection is shared or limited to projects, and a factory
step that lacks a scope is blocked with the words that say what to do.
