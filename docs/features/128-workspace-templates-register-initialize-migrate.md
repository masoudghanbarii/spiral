---
issue: 128
pr: 166
area: core
status: shipped
date: 2026-12-13
---
# workspace templates: register, initialize, migrate

A workspace can now be stood up from a registered template instead of
assembled by hand. `spiral template register` validates a `template.toml`
with its files and scripts and records it with a content hash;
`spiral workspace init` allocates the name under an advisory lease,
materialises the files byte-exact, runs the scripts and opens the pull
request (retrying only on conflict); `spiral workspace migrate up|down`
creates or removes the backing store. An idempotency key resumes an
interrupted setup without repeating a side effect.
