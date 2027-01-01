# Factory version notes

Notes carried with factory version changes (ADR-0001 D9). Each entry names
the behaviour that changed and the residual risks explicitly accepted with
it — gaps listed here are known and accepted, not assumed safe.

## Secret output redaction — issue #1641 / SPR-1407

### What the factory guarantees now

- Injected vault secrets live only in an in-memory `filled_values` registry
  (`spiral_core::filled_values`, re-exported as `spiral_exec::filled_values`),
  keyed by run id. Run teardown purges the run's entries on every exit path.
- Every span is scrubbed of live filled values before the append-only JSONL
  write (`TraceStore::append` → `redact_span`), every dashboard JSON / plain
  text HTTP response and WebSocket stream frame is scrubbed at egress
  (`spiral serve`), and runner stdout/stderr/error paths are scrubbed via
  `redact` (layered over #304's credential-shape redaction).
- The scrubber builds one Aho-Corasick automaton per registry generation
  (cached, rebuilt only when live values change, never per secret or per
  span) and runs in linear time over the payload. It matches whole values,
  prefixes, suffixes, and interior fragments down to a configurable minimum
  fragment length, and re-checks a position-mapped decoding pass covering
  percent-encoding, HTML entities and JSON string escapes, plus base64 of the
  whole value and of prefixes/suffixes.
- While a run holds filled values, screenshot and screencast capture is
  refused (`TraceStore::store_capture_frame` / `FilledValuesRegistry::capture_or_refuse`);
  no frame is produced or stored and a neutral `capture_refused` span is
  recorded instead. Unscreenable frames are refused the same way.
- Secrets shorter than the minimum length (default 8 characters, configurable
  via `min_secret_len` / `set_live_min_secret_len`) are refused injection into
  the registry and environment. Refusals are recorded in `refusals()` and, on
  the daemon path, appended as a value-free `secret_injection_refused` record
  to `<daemon_dir>/logs/daemon.jsonl` — never carrying the secret.

### Accepted residual gaps (known, documented, NOT silently assumed safe)

1. **Split secrets across fields, keys, or stream events.** A value broken
   into two pieces delivered as separate fields (e.g. `attrs.user_part` and
   `attrs.pass_part`), separate span attributes, or separate streamed
   events is scrubbed per text unit, never reassembled across boundaries.
   Fragments inside ONE string are caught; pieces split across distinct
   fields/records are an accepted gap.
2. **Layered / doubly encoded values.** The normalisation pass peels one
   decoding layer (percent-encoding, HTML entities, JSON escapes) plus a
   base64 layer matched by the automaton. Values wrapped in two or more
   stacked encodings (e.g. base64 of percent-encoded base64, or `%25…`
   double percent-encoding) are not recursively decoded and remain an
   accepted gap.
3. **Secret-derived cache files inside frozen paths.** Caches, build
   artefacts, tool state, or swap files that a child process writes directly
   into the worktree or frozen paths (`.git`, dependency caches, tool-specific
   caches) never pass through Spiral's span/event boundary and are not
   scrubbed by trace redaction. Frozen paths stay an input-side restriction
   (ADR-0001) and are not made safe for secrets by output scrubbing.
4. **Short fragments below `min_fragment_len`.** A secret cut so aggressively
   that fewer than `min_fragment_len` contiguous characters (default 6)
   survive in a single run cannot be matched without unacceptable false
   positives on ordinary prose; those tiny slivers are accepted rather than
   trading off false-positive redaction of normal text.
