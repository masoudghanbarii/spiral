---
issue: 2111
pr: 2111
area: factory
status: shipped
date: 2026-12-21
---
# Builders verify with the repo CI script before every push

Factory builders now gate every branch push — the first push and every
fix-up — on a green local `scripts/ci.sh fast`; its `cargo check
--all-targets` surfaces the same breakage CI would catch (including
struct-field ripples into test code) before a pull request run ever goes
red and spams the owner's inbox. When the script cannot run locally, the
builder falls back to the push-and-iterate loop, so CI remains the
authority either way.
